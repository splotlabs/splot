// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::warp_sub_mv_at;
use super::tip_field::TIP_AVERAGE_WEIGHTS;
use super::*;
use splot_parallel::{ThreadCount, WorkerPool};

/// Whole-field projection of one source, for direct unit tests.
#[expect(clippy::too_many_arguments)]
fn project_whole_temporal_motion_field(
    source: &TemporalMotionField,
    source_order_hint: u32,
    current_order_hint: u32,
    projection_step: usize,
    tmvp_unit_size8: usize,
    source_ref: usize,
    side: usize,
    target_ref: Option<usize>,
    ref_order_hints: &[Option<u32>],
    trajectories: Option<&mut TrajectoryState>,
    output: &mut ProjectedTemporalMotionField,
) {
    let prepared = TemporalProjectionSource::new(
        &source.metadata(),
        source.layout(),
        source_order_hint,
        current_order_hint,
        source_ref,
        side,
        target_ref,
        ref_order_hints,
    );
    let Some(prepared) = prepared else {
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
                band.as_mut().map(|band| (band, true)),
                &mut rows,
            );
        });
    }
}

#[test]
fn temporal_motion_block_stays_compact() {
    assert_eq!(size_of::<TemporalMotionBlock>(), 104);
    assert_eq!(size_of::<ProjectedTemporalMotionCell>(), 8);
}

#[test]
fn temporal_grid_cell_count_fits_at_maximum_frame_size() {
    let max_frame_dimension = 1_usize << 16;
    let max_mi_dimension = 2 * ((max_frame_dimension + 7) >> 3);
    let (width8, height8, cells) =
        allocate_temporal_grid(max_mi_dimension, max_mi_dimension, (), None).unwrap();
    assert_eq!((width8, height8), (8192, 8192));
    assert_eq!(cells.len(), width8 * height8);
}

#[test]
fn temporal_grid_rejects_impossible_capacity() {
    assert!(allocate_temporal_grid(1, usize::MAX, 0u8, None).is_none());
}

#[test]
fn projected_temporal_reset_reports_allocation_failure() {
    let mut field = ProjectedTemporalMotionField::default();
    let result = field.reset(2, usize::MAX);
    assert!(matches!(
        &result,
        Err(crate::DecodeError::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: splot_recon::PlaneId::Y,
                context: "inter projected temporal motion field"
            }
        })
    ));
}

#[test]
fn compact_temporal_motion_preserves_every_warp_shape() {
    let mvs = [
        MotionVector { row: 9, col: -7 },
        MotionVector { row: -5, col: 3 },
    ];
    let first = [1 << 16, 0, 2 << 16, 0, 1 << 16, -(1 << 16)];
    let second = [1 << 16, 0, -(3 << 16), 0, 1 << 16, 2 << 16];
    for warp_params in [
        [None, None],
        [Some(first), None],
        [None, Some(second)],
        [Some(first), Some(second)],
    ] {
        let motion = TemporalBlockMotion::new(mvs, warp_params);
        let mut walks = motion.cell_walks(4, 6, 2);
        for col in [6, 8, 10] {
            let walked = walks.each_mut().map(CellMvWalk::next);
            for list in 0..2 {
                let expected = warp_params[list]
                    .map_or(mvs[list], |params| warp_sub_mv_at(params, 4, 6, 8, col));
                assert_eq!(walked[list], expected);
            }
        }
    }
}

#[test]
fn odd_origin_warp_block_stores_round2_cells_sampled_at_its_own_rows() {
    let params = [1 << 16, 0, 2 << 16, 3 << 10, 5 << 10, (1 << 16) - (7 << 10)];
    let block = TemporalMotionBlock::new(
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
    );
    let mut field =
        TemporalMotionField::new_with_metadata(32, 32, true, (128, 128), &[Some(2)]).unwrap();
    field.record_block(block);
    let mut cells = Vec::new();
    for y in 0..16 {
        for x in 0..16 {
            let cell = field.cell(y, x).unwrap();
            if cell.ref_indices[0] == 0 {
                cells.push((y, x, cell.mvs[0]));
            }
        }
    }
    let expected: Vec<_> = [(1, 2, 3, 5), (1, 3, 3, 7), (2, 2, 5, 5), (2, 3, 5, 7)]
        .map(|(y8, x8, row, col)| {
            (
                y8,
                x8,
                compress_tmvp_mv(warp_sub_mv_at(params, 3, 5, row, col)),
            )
        })
        .to_vec();
    assert_eq!(cells, expected);
    assert_ne!(expected[0].2, expected[2].2);

    let layout = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut band = TemporalMotionBand::vacant(layout, &field.metadata());
    band.reset(layout, &field.metadata(), 1).unwrap();
    let crossing = TemporalMotionBlock::new(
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
    );
    band.record_blocks(&[crossing]).unwrap();
    for (x8, col) in [(2, 5), (3, 7)] {
        let cell = TemporalMotionCell::load(band.row(8).unwrap()[x8]);
        assert_eq!(
            cell.mvs[0],
            compress_tmvp_mv(warp_sub_mv_at(params, 15, 5, 17, col))
        );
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

#[test]
fn whole_field_round_trips_published_band_cells() {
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
    let layout = field.layout();
    let metadata = field.metadata();
    let expected = field.cell(0, 0);
    let bands: Vec<_> = field
        .into_bands()
        .into_iter()
        .map(TemporalMotionBand::into_shared)
        .collect();
    let mut first = bands[0].clone();
    let rebuilt = TemporalMotionField::from_bands(layout, &metadata, bands).unwrap();
    assert_eq!(
        rebuilt.row(0).unwrap().as_ptr(),
        first.row(0).unwrap().as_ptr()
    );

    assert_eq!(rebuilt.cell(0, 0), expected);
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
    let denied = first.record_blocks(&[clear, clear]);
    assert_eq!(rebuilt.cell(0, 0), expected);
    assert!(denied.is_err());
    assert_eq!(
        first
            .row(0)
            .unwrap()
            .first()
            .copied()
            .map(TemporalMotionCell::load),
        expected
    );
    drop(rebuilt);
    let address = first.row(0).unwrap().as_ptr();
    let marked = TemporalMotionBlock::new(
        0,
        0,
        2,
        2,
        4,
        4,
        1,
        [Some(0), None],
        [MotionVector { row: 8, col: -12 }, MotionVector::ZERO],
        [None; 2],
    );
    first.record_blocks(&[clear, marked]).unwrap();
    let cell = TemporalMotionCell::load(first.row(0).unwrap()[0]);
    assert_eq!(
        cell.mvs.map(uncompress_tmvp_mv),
        [MotionVector { row: 8, col: -12 }; 2]
    );
    first.record_blocks(&[marked, clear]).unwrap();
    assert_eq!(first.row(0).unwrap().as_ptr(), address);
    assert_ne!(
        first
            .row(0)
            .unwrap()
            .first()
            .copied()
            .map(TemporalMotionCell::load),
        expected
    );
}

#[test]
fn published_band_resets_keep_cell_capacity_after_readers_retire() {
    let layout = MotionFieldLayout::new(40, 8, 16).unwrap();
    let metadata = TemporalMotionField::empty().metadata();
    let mut band = TemporalMotionBand::vacant(layout, &metadata);
    band.reset(layout, &metadata, 0).unwrap();
    band = band.into_shared();
    let address = band.row(0).unwrap().as_ptr();
    for _ in 0..1200 {
        let reader = band.clone();
        assert!(band.reset(layout, &metadata, 0).is_err());
        assert_eq!(reader.row(0).unwrap().as_ptr(), address);
        drop(reader);
        band.reset(layout, &metadata, 0).unwrap();
        assert_eq!(band.row(0).unwrap().as_ptr(), address);
    }
}

#[test]
fn recycled_band_resets_every_cell_to_no_reference() {
    let layout = MotionFieldLayout::new(16, 16, 16).unwrap();
    let metadata = TemporalMotionField::new_with_metadata(16, 16, true, (64, 64), &[Some(2)])
        .unwrap()
        .metadata();
    let inter = TemporalMotionBlock::new(
        0,
        0,
        16,
        16,
        16,
        16,
        4,
        [Some(2), None],
        [MotionVector { row: 8, col: -12 }, MotionVector::ZERO],
        [None; 2],
    );
    let mut band = TemporalMotionBand::vacant(layout, &metadata);
    band.reset(layout, &metadata, 0).unwrap();
    band.record_blocks(&[inter]).unwrap();
    assert!(
        band.cells
            .cells()
            .iter()
            .all(|&cell| cell != TemporalMotionCell::STORED_EMPTY)
    );
    band = band.into_shared();
    drop(band.clone());
    band.reset(layout, &metadata, 0).unwrap();
    assert_eq!(band.cells.cells().len(), 64);
    assert!(
        band.cells
            .cells()
            .iter()
            .all(|&cell| cell == TemporalMotionCell::STORED_EMPTY)
    );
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

#[test]
fn skipped_clear_records_of_whole_cell_intra_leaves_leave_the_field_unchanged() {
    let (mi_rows, mi_cols) = (32, 32);
    let hints = [Some(2), Some(6)];
    let new_field = || {
        TemporalMotionField::new_with_metadata(mi_rows, mi_cols, true, (128, 128), &hints).unwrap()
    };
    let layout = MotionFieldLayout::new(mi_rows, mi_cols, 16).unwrap();
    let metadata = new_field().metadata();
    let fold_field = |records: &[TemporalMotionBlock]| {
        let mut field = new_field();
        field.record_blocks(records);
        field.contiguous_cells().to_vec()
    };
    let fold_bands = |records: &[TemporalMotionBlock]| {
        (0..layout.band_count())
            .map(|index| {
                let mut band = TemporalMotionBand::vacant(layout, &metadata);
                band.reset(layout, &metadata, index).unwrap();
                band.record_blocks(records).unwrap();
                band.cells.cells().to_vec()
            })
            .collect::<Vec<_>>()
    };
    for seed in 1..=8u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |bound: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % u64::from(bound)) as usize
        };
        let mut leaves = Vec::new();
        for sb_row in (0..mi_rows).step_by(16) {
            for sb_col in (0..mi_cols).step_by(16) {
                tile_leaves(&mut next, &mut leaves, [sb_row, sb_col, 16, 16]);
            }
        }
        let mut records: Vec<_> = leaves
            .into_iter()
            .map(|[row, col, h, w]| {
                let is_inter = next(2) == 0;
                let block = if is_inter {
                    let mv = |next: &mut dyn FnMut(u32) -> usize| MotionVector {
                        row: 1 + next(255) as i32,
                        col: -1 - next(255) as i32,
                    };
                    let second = next(2) == 0;
                    TemporalMotionBlock::new(
                        row,
                        col,
                        w,
                        h,
                        mi_rows,
                        mi_cols,
                        4,
                        [hints[0], hints[1].filter(|_| second)],
                        [mv(&mut next), mv(&mut next)],
                        [None; 2],
                    )
                } else {
                    TemporalMotionBlock::new(
                        row,
                        col,
                        w,
                        h,
                        mi_rows,
                        mi_cols,
                        4,
                        [None; 2],
                        [MotionVector::ZERO; 2],
                        [None; 2],
                    )
                };
                (block, is_inter || (row | col | w | h) & 1 != 0)
            })
            .collect();
        if seed % 2 == 0 {
            for i in (1..records.len()).rev() {
                records.swap(i, next(i as u32 + 1));
            }
        }
        let every: Vec<_> = records.iter().map(|&(block, _)| block).collect();
        let kept: Vec<_> = records
            .iter()
            .filter_map(|&(block, keep)| keep.then_some(block))
            .collect();
        assert!(kept.len() < every.len(), "seed {seed} skips no record");
        assert_eq!(fold_field(&every), fold_field(&kept), "seed {seed}");
        assert_eq!(fold_bands(&every), fold_bands(&kept), "seed {seed}");
    }
}

#[test]
fn spatial_derivation_uses_reference_trajectories() {
    let mut candidate = TrajectoryMotionField::new(2, 2).unwrap();
    candidate.set(
        0,
        0,
        MotionVector {
            row: -10,
            col: -192,
        },
    );
    let mut dst = TrajectoryMotionField::new(2, 2).unwrap();
    dst.set(0, 0, MotionVector { row: 12, col: 240 });
    let mut context = tip_context(4, vec![Some(0), Some(9)], 2, 2);
    context.trajectories = Some(TrajectoryState::from_fields(&[candidate, dst]));

    assert_eq!(
        context.derive_spatial_mv(1, 0, MotionVector { row: -12, col: -67 }, 0, 0),
        Some(MotionVector { row: 10, col: 365 })
    );
}

#[test]
fn compound_spatial_derivation_uses_both_reference_trajectories() {
    let mut candidate = TrajectoryMotionField::new(2, 2).unwrap();
    candidate.set(
        0,
        0,
        MotionVector {
            row: -10,
            col: -192,
        },
    );
    let mut dst0 = TrajectoryMotionField::new(2, 2).unwrap();
    dst0.set(0, 0, MotionVector { row: 12, col: 240 });
    let mut dst1 = TrajectoryMotionField::new(2, 2).unwrap();
    dst1.set(0, 0, MotionVector { row: -8, col: 100 });
    let mut context = tip_context(4, vec![Some(0), Some(9), Some(6)], 2, 2);
    context.trajectories = Some(TrajectoryState::from_fields(&[candidate, dst0, dst1]));

    assert_eq!(
        context.derive_compound_spatial_mvs([1, 2], 0, MotionVector { row: -12, col: -67 }, 0, 0,),
        Some([
            MotionVector { row: 10, col: 365 },
            MotionVector { row: -10, col: 225 }
        ])
    );
}

#[test]
fn spatial_derivation_projects_references_on_the_same_side() {
    let context = tip_context(10, vec![Some(8), Some(6)], 2, 2);

    assert_eq!(
        context.derive_spatial_mv(0, 1, MotionVector { row: 8, col: 12 }, 0, 0),
        Some(MotionVector { row: 4, col: 6 })
    );
}

/// § 7.12.2.16 with § 5.18.2 `FrameDistance`: a restricted candidate
/// reference lies at distance 127 on the past side, so a past target projects
/// it with the denominator clamped to `MAX_FRAME_DISTANCE`.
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

#[test]
fn spatial_derivation_projects_a_restricted_candidate_as_past() {
    let ref_frame_idx = [0, 1, 2];
    let state = ref_state(&[true; 3], &[3, u32::MAX, u32::MAX]);
    let hints = reference_order_hints(&ref_frame_idx, &state);
    let restricted = restricted_reference_mask(&ref_frame_idx, &state);
    assert_eq!(restricted, 0b110);
    let context = OrderHintMvContext::new(4, &hints, restricted);

    assert_eq!(
        context.derive_spatial_mv(0, 2, MotionVector { row: -80, col: 32 }),
        Some(MotionVector { row: -3, col: 1 })
    );
}

#[test]
fn trajectory_derivation_clamps_to_the_motion_vector_domain() {
    assert_eq!(
        derive_mv_from_trajectories(
            MotionVector {
                row: MV_LIMIT,
                col: -MV_LIMIT,
            },
            MotionVector {
                row: MV_LIMIT,
                col: -MV_LIMIT,
            },
            MotionVector {
                row: -MV_LIMIT,
                col: MV_LIMIT,
            },
        ),
        MotionVector {
            row: MV_LIMIT,
            col: -MV_LIMIT,
        }
    );
}

#[test]
fn tip_reference_pair_uses_the_nearest_past_and_future_references() {
    let context = tip_context(10, vec![Some(6), Some(9), Some(12), Some(15)], 4, 4);

    assert_eq!(
        context.tip_reference_pair(),
        Some(TipReferencePair {
            past_ref: 1,
            future_ref: 2,
            past_offset: 1,
            future_offset: -2,
            ref_offset: 3,
        })
    );
}

#[test]
fn tip_reference_pair_matches_sort_ref_order_for_equal_future_hints() {
    let context = tip_context(
        8,
        vec![
            Some(10),
            Some(7),
            Some(6),
            Some(10),
            Some(5),
            Some(4),
            Some(3),
        ],
        4,
        4,
    );

    assert_eq!(
        context.tip_reference_pair(),
        Some(TipReferencePair {
            past_ref: 1,
            future_ref: 3,
            past_offset: 1,
            future_offset: -2,
            ref_offset: 3,
        })
    );
}

#[test]
fn tip_reference_pair_uses_the_two_nearest_past_references() {
    let context = tip_context(10, vec![Some(2), Some(6), Some(9)], 4, 4);

    assert_eq!(
        context.tip_reference_pair(),
        Some(TipReferencePair {
            past_ref: 2,
            future_ref: 1,
            past_offset: 1,
            future_offset: 4,
            ref_offset: 3,
        })
    );
}

#[test]
fn tip_reference_pair_uses_positive_ref_offset_with_same_poc_future_ref() {
    let context = tip_context(1, vec![Some(0), Some(3), Some(1)], 4, 4);

    assert_eq!(
        context.tip_reference_pair(),
        Some(TipReferencePair {
            past_ref: 0,
            future_ref: 2,
            past_offset: 1,
            future_offset: 0,
            ref_offset: 1,
        })
    );
}

#[test]
fn backward_projection_negates_zero_offset_motion_vectors() {
    let mut source = TemporalMotionField::new(4, 4).unwrap();
    source.set_reference_metadata(true, (16, 16), &[Some(1)]);
    for (x8, reference) in [0, RESTRICTED_TEMPORAL_REF].into_iter().enumerate() {
        source.set_cell(
            0,
            x8,
            TemporalMotionCell {
                ref_indices: [INVALID_TEMPORAL_REF, reference],
                mvs: [
                    CompressedTemporalMv::ZERO,
                    compress_tmvp_mv(MotionVector { row: 16, col: -8 }),
                ],
            },
        );
    }
    let mut output = ProjectedTemporalMotionField::new(4, 4).unwrap();

    project_whole_temporal_motion_field(
        &source,
        1,
        2,
        1,
        8,
        0,
        1,
        None,
        &[Some(1)],
        None,
        &mut output,
    );

    for x8 in 0..2 {
        assert_eq!(
            output.cell(0, x8),
            Some(ProjectedTemporalMotionCell::new(
                true,
                MotionVector { row: -16, col: 8 },
                0
            ))
        );
    }
}

#[test]
fn reference_order_hints_exclude_invalid_and_restricted_slots() {
    let state = ref_state(&[true, false, true, true], &[8, 9, 12, u32::MAX]);
    assert_eq!(
        *reference_order_hints(&[0, 1, 2, 3], &state),
        [Some(8), None, Some(12), None]
    );
}

#[test]
fn metadata_constructor_resolves_block_references() {
    let ref_order_hints = [Some(1), None, Some(3)];
    for (block_hints, expected) in [
        ([Some(3), Some(1)], [2, 0]),
        ([Some(u32::MAX), Some(1)], [0, RESTRICTED_TEMPORAL_REF]),
    ] {
        let block = TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            4,
            block_hints,
            [
                MotionVector { row: 8, col: 16 },
                MotionVector { row: 24, col: 32 },
            ],
            [None; 2],
        );
        let mut field =
            TemporalMotionField::new_with_metadata(2, 2, true, (8, 8), &ref_order_hints).unwrap();
        field.record_block(block);

        assert_eq!(field.cell(0, 0).unwrap().ref_indices, expected);
    }
}

/// Field hints are ref_valid-gated and repeat hint 1; block hints are raw, so
/// hints 5 and 2 name no field slot.
#[test]
fn carried_slots_match_per_block_resolution_for_every_reference_pair() {
    let field_hints = [Some(1), None, Some(3), Some(1), Some(6), None, Some(9)];
    let raw_hints = [1, 5, 3, 1, 6, 2, 9];
    let lists = || (0..raw_hints.len()).map(Some).chain([None]);
    let near = MotionVector { row: 8, col: -24 };
    let far = MotionVector { row: 4096, col: 8 };
    let mut blocks = Vec::new();
    for ref0 in lists() {
        for ref1 in lists() {
            for mvs in [
                [near, MotionVector { row: -40, col: 16 }],
                [far, near],
                [near, far],
            ] {
                for _ in 0..2 {
                    blocks.push((ref0.map(|r| raw_hints[r]), ref1.map(|r| raw_hints[r]), mvs));
                }
            }
        }
    }
    let mi_cols = blocks.len() * 2;
    let blocks: Vec<_> = blocks
        .into_iter()
        .enumerate()
        .map(|(index, (hint0, hint1, mvs))| {
            TemporalMotionBlock::new(
                0,
                index * 2,
                2,
                2,
                2,
                mi_cols,
                4,
                [hint0, hint1],
                mvs,
                [None; 2],
            )
        })
        .collect();
    let frame_size = (mi_cols * 4, 8);

    let field = || {
        TemporalMotionField::new_with_metadata(2, mi_cols, true, frame_size, &field_hints).unwrap()
    };
    let mut per_block = field();
    for &block in &blocks {
        per_block.record_block(block);
    }
    let mut carried = field();
    carried.record_blocks(&blocks);

    assert_eq!(carried, per_block);
}

#[test]
fn merged_neighbour_records_write_the_same_field() {
    let (mi_rows, mi_cols) = (4, 11);
    let hints = [Some(2), Some(6)];
    let mv = MotionVector { row: 8, col: -12 };
    let record = |mi_col: usize, n4w: usize, mvs: [MotionVector; 2]| {
        TemporalMotionBlock::new(
            0, mi_col, n4w, 2, mi_rows, mi_cols, 4, hints, mvs, [None; 2],
        )
    };
    let blocks = [
        record(0, 2, [mv, MotionVector::ZERO]),
        record(2, 2, [mv, MotionVector::ZERO]),
        record(4, 2, [MotionVector::ZERO, mv]),
        record(6, 2, [MotionVector::ZERO, mv]),
        record(8, 2, [MotionVector::ZERO, mv]),
        record(10, 1, [MotionVector::ZERO, mv]),
    ];
    let mut merged = Vec::new();
    for block in blocks {
        TemporalMotionBlock::push_merged(&mut merged, true, block);
    }
    assert_eq!(merged.len(), 2);
    let mut kept = vec![record(0, 2, [mv, MotionVector::ZERO])];
    TemporalMotionBlock::push_merged(&mut kept, false, record(2, 2, [mv, MotionVector::ZERO]));
    TemporalMotionBlock::push_merged(&mut kept, true, record(4, 1, [mv, MotionVector::ZERO]));
    TemporalMotionBlock::push_merged(&mut kept, true, record(5, 2, [mv, MotionVector::ZERO]));
    assert_eq!(
        kept.len(),
        3,
        "records across a leaf boundary or after an odd width stay apart"
    );

    let field = |records: &[TemporalMotionBlock]| {
        let mut field = TemporalMotionField::new_with_metadata(
            mi_rows,
            mi_cols,
            true,
            (mi_cols * 4, mi_rows * 4),
            &hints,
        )
        .unwrap();
        field.record_blocks(records);
        field
    };
    assert_eq!(field(&merged), field(&blocks));
}

#[test]
fn compressed_component_matches_the_saturating_step_formula() {
    for value in -(1i32 << 17)..=(1 << 17) {
        let abs_value = value.unsigned_abs();
        let msb = 31u32.saturating_sub(abs_value.leading_zeros());
        let step_log2 = msb.saturating_sub(4);
        let magnitude = ((abs_value >> step_log2) + (step_log2 << 4)) as i32;
        let expected = if value < 0 { -magnitude } else { magnitude };
        assert_eq!(compress_tmvp_component(value), expected, "{value}");
    }
}

#[test]
fn single_reference_motion_is_stored_in_both_slots() {
    for source_list in 0..2 {
        let mut field = TemporalMotionField::new(2, 2).unwrap();
        field.set_reference_metadata(true, (8, 8), &[Some(7)]);
        let mut ref_order_hints = [None; 2];
        let mut mvs = [MotionVector::ZERO; 2];
        ref_order_hints[source_list] = Some(7);
        mvs[source_list] = MotionVector { row: 8, col: -12 };

        field.record_block(TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            8,
            ref_order_hints,
            mvs,
            [None; 2],
        ));

        let cell = field.cell(0, 0).unwrap();
        assert_eq!(cell.ref_indices, [0; 2]);
        assert_eq!(
            cell.mvs.map(uncompress_tmvp_mv),
            [MotionVector { row: 8, col: -12 }; 2]
        );
    }
}

#[test]
fn compound_references_are_stored_in_temporal_slot_order() {
    let cases = [
        ([Some(1), Some(3)], [Some(3), Some(1)]),
        ([Some(5), Some(6)], [Some(6), Some(5)]),
        ([Some(6), Some(3)], [Some(3), Some(6)]),
        ([Some(3), Some(6)], [Some(3), Some(6)]),
    ];
    for (input, expected) in cases {
        let mut field = TemporalMotionField::new(2, 2).unwrap();
        field.set_reference_metadata(true, (8, 8), &[Some(1), Some(3), Some(5), Some(6)]);
        field.record_block(TemporalMotionBlock::new(
            0,
            0,
            2,
            2,
            2,
            2,
            4,
            input,
            [
                MotionVector { row: 8, col: 16 },
                MotionVector { row: 24, col: 32 },
            ],
            [None; 2],
        ));

        let cell = field.cell(0, 0).unwrap();
        assert_eq!(
            cell.ref_indices
                .map(|index| field.ref_order_hints[usize::from(index)]),
            expected
        );
        let swapped = input != expected;
        assert_eq!(
            uncompress_tmvp_mv(cell.mvs[0]).row,
            if swapped { 24 } else { 8 }
        );
        assert_eq!(
            uncompress_tmvp_mv(cell.mvs[1]).row,
            if swapped { 8 } else { 24 }
        );
    }
}

#[test]
fn whole_block_record_writes_the_cells_of_its_8x8_records() {
    let (mi_rows, mi_cols) = (11, 13);
    let block = |mi_row, mi_col, n4w, n4h| {
        TemporalMotionBlock::new(
            mi_row,
            mi_col,
            n4w,
            n4h,
            mi_rows,
            mi_cols,
            4,
            [Some(1), Some(6)],
            [
                MotionVector { row: 8, col: -16 },
                MotionVector { row: -24, col: 40 },
            ],
            [None; 2],
        )
    };
    let new_field = || {
        let mut field = TemporalMotionField::new(mi_rows, mi_cols).unwrap();
        field.set_reference_metadata(true, (52, 44), &[Some(1), Some(6)]);
        field
    };
    for (mi_row, mi_col, n4w, n4h) in [(1, 3, 4, 6), (5, 7, 8, 8), (8, 10, 6, 4), (0, 0, 2, 2)] {
        let (mut whole, mut split) = (new_field(), new_field());
        whole.record_block(block(mi_row, mi_col, n4w, n4h));
        let per_8x8: Vec<_> = (0..n4h)
            .step_by(2)
            .flat_map(|y| {
                (0..n4w)
                    .step_by(2)
                    .map(move |x| block(mi_row + y, mi_col + x, (n4w - x).min(2), (n4h - y).min(2)))
            })
            .collect();
        split.record_blocks(&per_8x8);
        assert_ne!(whole.cell(mi_row >> 1, mi_col >> 1), new_field().cell(0, 0));
        for y8 in 0..whole.height8 {
            for x8 in 0..whole.width8 {
                assert_eq!(whole.cell(y8, x8), split.cell(y8, x8), "({y8}, {x8})");
            }
        }
    }
}

#[test]
fn step_two_projection_samples_and_stores_on_the_even_grid() {
    let mut source = TemporalMotionField::new(8, 8).unwrap();
    source.set_reference_metadata(true, (32, 32), &[Some(0)]);
    for x8 in 0..source.width8 {
        source.set_cell(
            0,
            x8,
            TemporalMotionCell {
                ref_indices: [0, INVALID_TEMPORAL_REF],
                mvs: [
                    compress_tmvp_mv(MotionVector { row: 0, col: -64 }),
                    CompressedTemporalMv::ZERO,
                ],
            },
        );
    }
    let mut other = TemporalMotionField::new(8, 8).unwrap();
    other.set_reference_metadata(true, (32, 32), &[]);

    let mut context = TemporalMvContext::from_references(
        (8, 8),
        2,
        TemporalProjectionConfig {
            frame_size: (32, 32),
            step: 2,
            unit_size8: 8,
            enable_tip: false,
            enable_trajectory: false,
            reduced: false,
            bru_ref: None,
        },
        &[0, 1],
        &[true, true],
        &[1, 3],
        &[Some(Arc::new(source)), Some(Arc::new(other))],
    )
    .unwrap();

    assert!(context.field.cell(0, 0).unwrap().valid);
    assert!(context.field.cell(0, 2).unwrap().valid);
    assert!(!context.field.cell(0, 1).unwrap().valid);
    assert!(!context.field.cell(0, 3).unwrap().valid);

    context.fill_sampling_gaps(2, 16);
    assert_eq!(context.field.cell(0, 1), context.field.cell(0, 0));
    assert_eq!(context.field.cell(0, 3), context.field.cell(0, 2));
}

#[test]
fn backward_projection_preserves_source_to_current_direction() {
    let project = |threads| {
        WorkerPool::new(ThreadCount::from(threads))
            .unwrap()
            .install(|| {
                let mut source = TemporalMotionField::new(18, 56).unwrap();
                source.set_reference_metadata(true, (56 * 8, 18 * 8), &[Some(9)]);
                source.set_cell(
                    8,
                    26,
                    TemporalMotionCell {
                        ref_indices: [INVALID_TEMPORAL_REF, 0],
                        mvs: [
                            CompressedTemporalMv::ZERO,
                            compress_tmvp_mv(MotionVector { row: 10, col: 232 }),
                        ],
                    },
                );
                let mut output = ProjectedTemporalMotionField::new(18, 56).unwrap();
                project_whole_temporal_motion_field(
                    &source,
                    4,
                    2,
                    1,
                    8,
                    0,
                    1,
                    None,
                    &[],
                    None,
                    &mut output,
                );
                output
            })
    };
    let output = project(1);

    assert_eq!(
        output.cell(8, 25),
        Some(ProjectedTemporalMotionCell::new(
            true,
            MotionVector {
                row: -10,
                col: -232,
            },
            5
        ))
    );
    assert!(!output.cell(8, 27).unwrap().valid);
    assert_eq!(output, project(4));
}

#[test]
fn projection_records_zero_offset_reference() {
    let mut source = TemporalMotionField::new(4, 4).unwrap();
    source.set_reference_metadata(true, (16, 16), &[Some(4)]);
    source.set_cell(
        0,
        0,
        TemporalMotionCell {
            ref_indices: [0, INVALID_TEMPORAL_REF],
            mvs: [CompressedTemporalMv::ZERO; 2],
        },
    );
    let mut output = ProjectedTemporalMotionField::new(4, 4).unwrap();

    project_whole_temporal_motion_field(
        &source,
        4,
        2,
        1,
        8,
        0,
        0,
        None,
        &[Some(4)],
        None,
        &mut output,
    );

    assert_eq!(
        output.cell(0, 0),
        Some(ProjectedTemporalMotionCell::new(
            true,
            MotionVector::ZERO,
            0
        ))
    );
}

/// AV2 § 7.22 stores a restricted `refIdx`; § 7.9.3 projects it with
/// `refOffset = 0` (07-decoding-process.md:2304).
#[test]
fn projection_records_restricted_reference_with_zero_offset() {
    let state = ref_state(&[true, true], &[2, u32::MAX]);
    let hints = reference_order_hints(&[0, 1], &state);
    let mut source = TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &hints).unwrap();
    let mv = MotionVector { row: 8, col: -16 };
    source.record_block(TemporalMotionBlock::new(
        0,
        0,
        4,
        4,
        4,
        4,
        8,
        [Some(u32::MAX), None],
        [mv, MotionVector::ZERO],
        [None; 2],
    ));
    let mut output = ProjectedTemporalMotionField::new(4, 4).unwrap();

    project_whole_temporal_motion_field(
        &source,
        8,
        6,
        1,
        8,
        0,
        0,
        None,
        &[Some(2), Some(8)],
        None,
        &mut output,
    );

    for (y8, x8) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        assert_eq!(
            output.cell(y8, x8),
            Some(ProjectedTemporalMotionCell::new(true, mv, 0))
        );
    }
}

#[test]
fn projection_replaces_only_for_the_mapped_target_reference_index() {
    let source = |stored_hint| {
        let mut source = TemporalMotionField::new(4, 4).unwrap();
        source.set_reference_metadata(true, (16, 16), &[Some(stored_hint)]);
        source.set_cell(
            0,
            0,
            TemporalMotionCell {
                ref_indices: [0, INVALID_TEMPORAL_REF],
                mvs: [CompressedTemporalMv::ZERO; 2],
            },
        );
        source
    };
    let shared_hint = 6;
    let ref_order_hints = [Some(shared_hint), Some(shared_hint), Some(7), Some(4)];
    let project = |target_ref| {
        let mut trajectories = TrajectoryState::new((4, 4), 4, 1, 8).unwrap();
        let mut output = ProjectedTemporalMotionField::new(4, 4).unwrap();
        for (source, source_hint, source_ref, target_ref) in [
            (source(0), 4, 3, None),
            (source(shared_hint), 7, 2, target_ref),
        ] {
            project_whole_temporal_motion_field(
                &source,
                source_hint,
                8,
                1,
                8,
                source_ref,
                0,
                target_ref,
                &ref_order_hints,
                Some(&mut trajectories),
                &mut output,
            );
        }
        let offset = output.cell(0, 0).unwrap().ref_offset();
        (offset, trajectories.trajectory_cell(2, 0, 0))
    };

    assert_eq!(project(Some(1)), (4, None));
    assert_eq!(project(Some(0)), (1, Some(MotionVector::ZERO)));
}

#[test]
fn zero_offset_projection_uses_the_zero_divisor_multiplier() {
    assert_eq!(
        project_mv(MotionVector { row: 24, col: -40 }, 3, 0),
        MotionVector::ZERO
    );
}

#[test]
fn projection_is_total_over_untrusted_integer_inputs() {
    for numerator in [
        i32::MIN,
        -MAX_FRAME_DISTANCE,
        0,
        MAX_FRAME_DISTANCE,
        i32::MAX,
    ] {
        for denominator in [i32::MIN, -1, 0, MAX_FRAME_DISTANCE, i32::MAX] {
            let projected = project_mv(
                MotionVector {
                    row: i32::MIN,
                    col: i32::MAX,
                },
                numerator,
                denominator,
            );
            assert!(projected.row.abs() <= MV_LIMIT && projected.col.abs() <= MV_LIMIT);
        }
    }
}

#[test]
fn tip_candidate_distinguishes_absent_from_present_invalid_cells() {
    let mut context = tip_context(4, vec![Some(2), Some(6)], 2, 2);
    context.tip = Some(tip_projection(TipReferencePair {
        past_ref: 0,
        future_ref: 1,
        past_offset: 2,
        future_offset: -2,
        ref_offset: 4,
    }));
    let base = MotionVector { row: 3, col: -5 };
    assert_eq!(context.tip_candidate(0, 0, base), Some([base; 2]));

    context.field = ProjectedTemporalMotionField::default();
    assert_eq!(context.tip_candidate(0, 0, base), None);
}

#[test]
fn bounded_tmvp_projection_matches_wide_projection() {
    let components = [-REFMVS_LIMIT, -1024, -1, 0, 1, 1024, REFMVS_LIMIT];
    for &component in &components {
        let mv = MotionVector {
            row: component,
            col: -component,
        };
        for numerator in -MAX_FRAME_DISTANCE..=MAX_FRAME_DISTANCE {
            for denominator in 0..=MAX_FRAME_DISTANCE {
                assert_eq!(
                    project_tmvp_mv(mv, numerator, denominator),
                    project_mv(mv, numerator, denominator),
                );
            }
        }
    }
    let wide = MotionVector {
        row: REFMVS_LIMIT + 1,
        col: -(REFMVS_LIMIT + 1),
    };
    assert_eq!(project_tmvp_mv(wide, 31, 1), project_mv(wide, 31, 1));
}

#[test]
fn side_rejected_projection_still_extends_existing_trajectory() {
    let mut trajectories = TrajectoryState::new((112, 252), 6, 1, 8).unwrap();
    trajectories.whole_band().unwrap().observe_projection(
        0,
        Some(1),
        54,
        125,
        MotionVector { row: 64, col: -256 },
        1,
        2,
        false,
    );
    let mut source = TemporalMotionField::new(112, 252).unwrap();
    source.set_reference_metadata(true, (1008, 448), &[Some(0)]);
    source.record_block(TemporalMotionBlock::new(
        110,
        242,
        2,
        2,
        112,
        252,
        4,
        [Some(0), None],
        [MotionVector { row: 36, col: -160 }, MotionVector::ZERO],
        [None; 2],
    ));
    let mut output = ProjectedTemporalMotionField::new(112, 252).unwrap();

    project_whole_temporal_motion_field(
        &source,
        4,
        5,
        1,
        8,
        1,
        1,
        None,
        &[Some(6), Some(4), None, None, None, Some(0)],
        Some(&mut trajectories),
        &mut output,
    );

    let fields = trajectories.into_fields();
    assert_eq!(
        fields[5].cell(54, 123),
        Some(MotionVector { row: 68, col: -288 })
    );
    assert!(output.cells.iter().all(|cell| !cell.valid));
}

#[test]
fn sampling_gap_does_not_average_across_tmvp_units() {
    let mut context = tip_context(2, vec![Some(0)], 2, 36);
    context
        .field
        .set(0, 14, MotionVector { row: 8, col: 16 }, 2, true);
    context
        .field
        .set(0, 16, MotionVector { row: 24, col: 80 }, 4, true);

    context.fill_sampling_gaps(2, 16);

    assert_eq!(context.field.cell(0, 15), context.field.cell(0, 14));
    assert_eq!(context.field.cell(0, 17), context.field.cell(0, 16));
}

#[test]
fn sampling_gap_scales_and_averages_only_valid_neighbours() {
    let mut context = tip_context(2, vec![Some(0)], 6, 10);
    for (y8, x8, row, col, offset) in [
        (0, 0, 32, -6, 4),
        (0, 2, 9, 11, 2),
        (2, 0, -33, 23, 8),
        (2, 2, 12, -18, 4),
        (0, 4, -2048, 2047, 0),
    ] {
        context
            .field
            .set(y8, x8, MotionVector { row, col }, offset, true);
    }

    context.fill_sampling_gaps(2, 8);

    for (y8, x8, row, col, offset) in [
        (0, 1, 25, 8, 4),
        (1, 0, 8, 3, 4),
        (1, 1, 11, 3, 4),
        (0, 3, 5, 6, 2),
        (1, 3, 5, 1, 2),
        (1, 4, -2048, 2047, 0),
    ] {
        assert_eq!(
            context.field.cell(y8, x8),
            Some(ProjectedTemporalMotionCell::new(
                true,
                MotionVector { row, col },
                offset
            ))
        );
    }
    assert!(!context.field.cell(2, 4).unwrap().valid);
}

#[test]
fn temporal_projection_stays_within_the_vertical_tmvp_unit() {
    assert!(!tmvp_position_is_near(52, 107, 47, 107, 2, 16));
    assert!(tmvp_position_is_near(47, 107, 47, 107, 2, 16));
}

#[test]
fn step_one_projection_uses_64_pixel_tmvp_unit_bounds() {
    assert!(!tmvp_position_is_near(52, 107, 47, 107, 1, 8));
    assert!(tmvp_position_is_near(47, 107, 47, 107, 1, 8));
    assert!(tmvp_position_is_near(47, 100, 47, 107, 1, 8));
    assert!(!tmvp_position_is_near(47, 99, 47, 107, 1, 8));
    assert!(tmvp_position_is_near(47, 115, 47, 107, 1, 8));
    assert!(!tmvp_position_is_near(47, 116, 47, 107, 1, 8));
}

#[test]
fn tip_projection_fills_unsampled_units_and_adds_the_block_mv() {
    let mut context = tip_context(10, vec![Some(8), Some(12)], 4, 4);
    context
        .field
        .set(0, 0, MotionVector { row: 8, col: -16 }, 4, true);

    let references = context.tip_reference_pair().unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 2, 2, false)
        })
        .is_ok()
    );
    assert_eq!(context.tip_references(), context.tip_reference_pair());
    let expected = [
        MotionVector { row: 5, col: -6 },
        MotionVector { row: -3, col: 10 },
    ];
    for y8 in 0..2 {
        for x8 in 0..2 {
            assert_eq!(
                context.tip_candidate(y8, x8, MotionVector { row: 1, col: 2 }),
                Some(expected)
            );
        }
    }
}

#[test]
fn tip_temporal_scaling_clamps_to_the_reference_mv_domain() {
    let mut context = tip_context(10, vec![Some(6), Some(15)], 2, 2);
    context.field.set(
        0,
        0,
        MotionVector {
            row: -256,
            col: 256,
        },
        1,
        true,
    );

    let references = context.tip_reference_pair().unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 1, 8, false)
        })
        .is_ok()
    );
    assert_eq!(
        context.field.cell(0, 0),
        Some(ProjectedTemporalMotionCell::new(
            true,
            MotionVector {
                row: -REFMVS_LIMIT,
                col: REFMVS_LIMIT,
            },
            9
        ))
    );
}

#[test]
fn tip_step_one_hole_fill_stays_within_64_pixel_tmvp_units() {
    let mut context = tip_context(10, vec![Some(8), Some(12)], 2, 32);
    context
        .field
        .set(0, 7, MotionVector { row: 8, col: -16 }, 4, true);

    let references = context.tip_reference_pair().unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 1, 8, true)
        })
        .is_ok()
    );
    assert_eq!(
        context.tip_candidate(0, 8, MotionVector::ZERO),
        Some([MotionVector::ZERO; 2])
    );
}

#[test]
fn tip_candidate_clamps_motion_field_coordinates_to_the_frame() {
    let references = TipReferencePair {
        past_ref: 0,
        future_ref: 1,
        past_offset: -1,
        future_offset: 1,
        ref_offset: 1,
    };
    let context = TemporalMvContext::with_tip_sample(
        4,
        4,
        references,
        1,
        1,
        MotionVector { row: 16, col: 32 },
    )
    .unwrap();

    assert_eq!(
        context.tip_candidate(usize::MAX, usize::MAX, MotionVector::ZERO),
        context.tip_candidate(1, 1, MotionVector::ZERO)
    );
}

#[test]
fn tip_newly_averaged_sample_keeps_the_scaled_reference_offset() {
    let mut context = tip_context(10, vec![Some(6), Some(15)], 2, 32);
    context
        .field
        .set(0, 14, MotionVector { row: 18, col: -36 }, 9, true);

    let references = context.tip_reference_pair().unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 2, 16, true)
        })
        .is_ok()
    );
    let cell = context.field.cell(0, 11).unwrap();
    assert_eq!(
        cell,
        ProjectedTemporalMotionCell::new(true, MotionVector { row: 18, col: -36 }, 9)
    );
}

#[test]
fn tip_averaging_never_inherits_the_previous_frame_between_sampled_cells() {
    let mut context = tip_context(10, vec![Some(6), Some(15)], 4, 8);
    for y8 in 0..2 {
        for x8 in 0..4 {
            context
                .field
                .set(y8, x8, MotionVector { row: 18, col: -36 }, 9, true);
        }
    }
    let references = context.tip_reference_pair().unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 1, 8, true)
        })
        .is_ok()
    );

    context.field.reset(4, 8).unwrap();
    assert!(
        crate::test_support::with_auto_backend!(backend => {
            context.prepare_tip(backend, references, 2, 16, true)
        })
        .is_ok()
    );

    for y8 in 0..2 {
        for x8 in 0..4 {
            assert_eq!(
                context.field.cell(y8, x8),
                Some(ProjectedTemporalMotionCell::default()),
                "cell ({y8}, {x8}) kept the previous frame's TIP motion"
            );
        }
    }
}

/// AV2 § 7.10.4 `Round2Signed(sum * Weight_Div_Mult[count], 16)`.
fn divide_tip_average(value: i32, count: usize) -> i32 {
    let weight = i64::from(TIP_AVERAGE_WEIGHTS[count]);
    splot_recon::math::round2_signed(i64::from(value) * weight, 16) as i32
}

/// The whole-field § 7.10.4 reference: scale every cell, fill holes, then average
/// through a row scratch.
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
                let mv = project_tmvp_mv(cell.mv(), references.ref_offset, cell.ref_offset());
                MotionVector {
                    row: mv.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
                    col: mv.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
                }
            });
            let mv = projected.unwrap_or(MotionVector::ZERO);
            ProjectedTemporalMotionCell::new(projected.is_some(), mv, references.ref_offset)
        } else {
            ProjectedTemporalMotionCell::default()
        };
    }
    if fill_holes {
        let units = |range: usize| {
            (0..range)
                .step_by(unit)
                .map(move |start| (start, (start + unit).min(range)))
        };
        for (block_y, end_y) in units(height8) {
            for (block_x, end_x) in units(width8) {
                for y8 in (block_y..end_y).step_by(step) {
                    for x8 in (block_x..end_x).step_by(step) {
                        let index = y8 * width8 + x8;
                        let source = field.cells[index];
                        let mut fill = |destination: usize| {
                            if !field.cells[destination].valid {
                                field.cells[destination] = source;
                            }
                        };
                        if y8 >= block_y + step {
                            fill(index - step * width8);
                        }
                        if x8 >= block_x + step {
                            fill(index - step);
                        }
                        if y8 + step < end_y {
                            fill(index + step * width8);
                        }
                        if x8 + step < end_x {
                            fill(index + step);
                        }
                    }
                }
            }
        }
        let filled = field.cells.clone();
        for (block_y, end_y) in units(height8) {
            for (block_x, end_x) in units(width8) {
                for y8 in (block_y..end_y).step_by(step) {
                    for x8 in (block_x..end_x).step_by(step) {
                        let index = y8 * width8 + x8;
                        let mut neighbours = vec![index];
                        if y8 >= block_y + step {
                            neighbours.push(index - step * width8);
                        }
                        if x8 >= block_x + step {
                            neighbours.push(index - step);
                        }
                        if y8 + step < end_y {
                            neighbours.push(index + step * width8);
                        }
                        if x8 + step < end_x {
                            neighbours.push(index + step);
                        }
                        let valid: Vec<_> = neighbours
                            .iter()
                            .map(|&i| filled[i])
                            .filter(|cell| cell.valid)
                            .collect();
                        field.cells[index] = if valid.is_empty() {
                            ProjectedTemporalMotionCell::default()
                        } else {
                            let sum = |component: fn(MotionVector) -> i32| {
                                valid.iter().map(|cell| component(cell.mv())).sum()
                            };
                            ProjectedTemporalMotionCell::new(
                                true,
                                MotionVector {
                                    row: divide_tip_average(sum(|mv| mv.row), valid.len()),
                                    col: divide_tip_average(sum(|mv| mv.col), valid.len()),
                                },
                                filled[index].ref_offset(),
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
            let mut sum = anchor.mv();
            let mut count = 1;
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
                    let neighbor = anchors[ny * width8 + nx];
                    if neighbor.valid {
                        let mv = project_tmvp_mv(
                            neighbor.mv(),
                            anchor.ref_offset(),
                            neighbor.ref_offset(),
                        );
                        sum.row += mv.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT);
                        sum.col += mv.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT);
                        count += 1;
                    }
                }
            }
            let weight = (256 + count / 2) / count;
            let average =
                |v: i32| splot_recon::math::round2_signed(i64::from(v * weight), 8) as i32;
            *dst = ProjectedTemporalMotionCell::new(
                true,
                MotionVector {
                    row: average(sum.row),
                    col: average(sum.col),
                },
                anchor.ref_offset(),
            );
        }
    }
}

#[test]
fn unit_tip_preparation_matches_the_whole_field_passes() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    for case in 0..600 {
        let (step, unit) = [(1, 8), (2, 8), (2, 16), (1, 16), (2, 2)][case % 5];
        let fill_holes = case % 3 != 0;
        let density = [0, 100, 50, 90, 97][(case / 5) % 5];
        let (height8, width8) = (1 + next(40) as usize, 1 + next(40) as usize);
        let mut field = ProjectedTemporalMotionField::new(height8 * 2, width8 * 2).unwrap();
        for cell in &mut field.cells {
            let mv = MotionVector {
                row: next(5000) as i32 - 2500,
                col: next(65_535) as i32 - 32_767,
            };
            *cell = ProjectedTemporalMotionCell::new(next(100) < density, mv, next(40) as i32 - 4);
        }
        let references = TipReferencePair {
            past_ref: 0,
            future_ref: 1,
            past_offset: -1,
            future_offset: 1,
            ref_offset: next(33) as i32 - 1,
        };
        let mut expected = field.clone();
        reference_prepare_tip_field(&mut expected, references, step, unit, fill_holes);
        crate::test_support::with_auto_backend!(backend => {
            prepare_tip_field(backend, &mut field, references, step, unit, fill_holes)
        })
        .unwrap();
        assert_eq!(
            field, expected,
            "case {case}: step {step} unit {unit} holes {fill_holes}"
        );
    }
}

/// Vectors mostly within `REFMVS_LIMIT`, so whole rows take the lane path,
/// with rows at the limit and just past it.
#[test]
fn narrow_tip_preparation_matches_the_whole_field_passes() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    let units = [
        (1, 8),
        (1, 2),
        (1, 4),
        (1, 16),
        (1, 12),
        (1, 8),
        (1, 1),
        (2, 8),
        (2, 16),
        (2, 2),
        (2, 4),
    ];
    for case in 0..9000 {
        let (step, unit) = units[case % units.len()];
        let fill_holes = case % 3 != 0;
        let density = [0, 100, 50, 90, 97][(case / 5) % 5];
        let (height8, width8) = (1 + next(40) as usize, 1 + next(40) as usize);
        let mut field = ProjectedTemporalMotionField::new(height8 * 2, width8 * 2).unwrap();
        let shape = (case / 25) % 4;
        for cell in &mut field.cells {
            let row = match shape {
                0 => next(4095) as i32 - 2047,
                1 => next(4097) as i32 - 2048,
                2 => [2047, -2047][next(2) as usize],
                _ => next(65_535) as i32 - 32_767,
            };
            let col = if shape == 2 {
                [2047, -2047][next(2) as usize]
            } else {
                next(4095) as i32 - 2047
            };
            let offset = if (case / 7).is_multiple_of(2) {
                next(40) as i32 - 4
            } else {
                [1, 31][next(2) as usize]
            };
            *cell = ProjectedTemporalMotionCell::new(
                next(100) < density,
                MotionVector { row, col },
                offset,
            );
        }
        let references = TipReferencePair {
            past_ref: 0,
            future_ref: 1,
            past_offset: -1,
            future_offset: 1,
            ref_offset: [next(33) as i32 - 1, 31, -31, next(80) as i32 - 40][(case / 11) % 4],
        };
        let mut expected = field.clone();
        reference_prepare_tip_field(&mut expected, references, step, unit, fill_holes);
        crate::test_support::with_auto_backend!(backend => {
            prepare_tip_field(backend, &mut field, references, step, unit, fill_holes)
        })
        .unwrap();
        assert_eq!(
            field, expected,
            "case {case}: step {step} unit {unit} holes {fill_holes}"
        );
    }
}

#[test]
fn refresh_reuses_projected_and_trajectory_storage() {
    let config = TemporalProjectionConfig {
        frame_size: (64, 64),
        step: 1,
        unit_size8: 8,
        enable_tip: false,
        enable_trajectory: true,
        reduced: false,
        bru_ref: None,
    };
    let ref_frame_idx = [0];
    let ref_valid = [false];
    let ref_order_hint = [u32::MAX];
    let ref_motion_fields = [None];
    let mut context = TemporalMvContext::from_references(
        (16, 16),
        0,
        config,
        &ref_frame_idx,
        &ref_valid,
        &ref_order_hint,
        &ref_motion_fields,
    )
    .unwrap();
    let field_ptr = context.field.cells.as_ptr();
    let trajectories = context.trajectories.as_ref().unwrap();
    let trajectory_ptr = trajectories.cells.as_ptr();
    let positions_ptr = trajectories.scratch.positions.as_ptr();

    let parked = TemporalProjectionConfig {
        enable_trajectory: false,
        ..config
    };
    let state = ref_state(&ref_valid, &ref_order_hint);
    for config in [parked, parked, config] {
        crate::test_support::with_auto_backend!(backend => {
            context.refresh_from_references(
                backend,
                (16, 16),
                1,
                config,
                &ref_frame_idx,
                &state,
                &ref_motion_fields,
            )
        })
        .unwrap();
        assert!(context.trajectories.is_some() || context.trajectory_scratch.is_some());
    }

    let trajectories = context.trajectories.as_ref().unwrap();
    assert_eq!(context.field.cells.as_ptr(), field_ptr);
    assert_eq!(trajectories.cells.as_ptr(), trajectory_ptr);
    assert_eq!(trajectories.scratch.positions.as_ptr(), positions_ptr);
}

#[test]
fn trajectories_do_not_change_the_projected_motion_field() {
    let project = |enable_trajectory| {
        let mut source = TemporalMotionField::new(8, 8).unwrap();
        source.set_reference_metadata(true, (32, 32), &[Some(1)]);
        for x8 in 0..source.width8 {
            source.set_cell(
                1,
                x8,
                TemporalMotionCell {
                    ref_indices: [0, INVALID_TEMPORAL_REF],
                    mvs: [
                        compress_tmvp_mv(MotionVector { row: 12, col: -40 }),
                        CompressedTemporalMv::ZERO,
                    ],
                },
            );
        }
        let mut other = TemporalMotionField::new(8, 8).unwrap();
        other.set_reference_metadata(true, (32, 32), &[]);
        TemporalMvContext::from_references(
            (8, 8),
            2,
            TemporalProjectionConfig {
                frame_size: (32, 32),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1],
            &[true, true],
            &[3, 1],
            &[Some(Arc::new(source)), Some(Arc::new(other))],
        )
        .unwrap()
    };
    let traced = project(true);
    let untraced = project(false);

    let traced_view = traced.view();
    assert!((0..2).any(|reference| {
        (0..4).any(|y8| (0..4).any(|x8| traced_view.trajectory_cell(reference, y8, x8).is_some()))
    }));
    assert!(untraced.trajectories.is_none());
    assert!(traced.field.cells.iter().any(|cell| cell.valid));
    assert_eq!(traced.field, untraced.field);
}

#[test]
fn refresh_rejects_a_malformed_selected_projection_source() {
    let mut past = TemporalMotionField::empty();
    past.set_reference_metadata(true, (0, 0), &[Some(12)]);
    let mut future = TemporalMotionField::empty();
    future.set_reference_metadata(true, (0, 0), &[Some(8)]);
    let mut context = TemporalMvContext::empty();

    let state = ref_state(&[true, true], &[8, 12]);
    let result = crate::test_support::with_auto_backend!(backend => {
        context.refresh_from_references(
            backend,
            (0, 0),
            10,
            TemporalProjectionConfig {
                frame_size: (0, 0),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory: false,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1],
            &state,
            &[Some(Arc::new(past)), Some(Arc::new(future))],
        )
    });
    assert!(matches!(
        result,
        Err(crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterTemporalMotionState
        })
    ));
    if let Err(error) = result {
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
    }
}

#[test]
fn frame_temporal_storage_reuses_bands_and_clears_previous_products() {
    let mut context = TemporalMvContext::empty();
    let layout = MotionFieldLayout::new(64, 64, 16).unwrap();
    let mut addresses = Vec::new();
    for iteration in 0..1200 {
        let plan = context
            .begin_banded_refresh(
                layout,
                1,
                TemporalProjectionConfig {
                    frame_size: (256, 256),
                    step: 1,
                    unit_size8: 8,
                    enable_tip: false,
                    enable_trajectory: iteration % 2 == 0,
                    reduced: false,
                    bru_ref: None,
                },
                &[0],
                &ref_state(&[true], &[0]),
                &[None],
                &[None],
                None,
                false,
                false,
            )
            .unwrap();
        for index in 0..plan.len() {
            assert!(
                context.banded.as_ref().unwrap().bands[index]
                    .published
                    .get()
                    .is_none()
            );
            crate::test_support::with_auto_backend!(backend => {
                plan.project(backend, &context, index, |_, _| None)
            })
            .unwrap();
            let result = context.banded.as_ref().unwrap().bands[index]
                .published
                .get()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(result.field.iter().all(|cell| !cell.valid));
            let guard = context.acquire_band_trajectories(index);
            assert_eq!(guard.view().trajectory_cell(0, result.row_base8, 0), None);
            let address = result.field.as_ptr();
            if iteration == 0 {
                addresses.push(address);
            } else {
                assert_eq!(address, addresses[index]);
            }
        }
    }
}

#[test]
fn a_band_projects_once_the_same_band_of_every_reference_field_is_published() {
    use crate::prediction::inter::MotionFieldHandle;
    let layout = MotionFieldLayout::new(64, 16, 16).unwrap();
    let source = TemporalMotionField::metadata_only(layout, true, (64, 256), &[Some(1)]);
    let other = TemporalMotionField::metadata_only(layout, true, (64, 256), &[Some(3)]);
    let metadata = [Some(source.metadata()), Some(other.metadata())];
    let mut context = TemporalMvContext::empty();
    let plan = context
        .begin_banded_refresh(
            layout,
            2,
            TemporalProjectionConfig {
                frame_size: (64, 256),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory: false,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1],
            &ref_state(&[true, true], &[3, 1]),
            &metadata,
            &[Some(layout), Some(layout)],
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(plan.len(), 4);
    let fields = [source, other].map(|field| {
        let handle = MotionFieldHandle::pending_with_layout(layout);
        handle.begin_bands(&field.metadata()).unwrap();
        Some(handle)
    });
    let band = 1;
    let reads: Vec<_> = plan.requirements(band).collect();
    assert!(!reads.is_empty());
    assert!(
        reads.iter().all(|&(_, read)| read == band),
        "§ 7.9.8 keeps a projection in its row"
    );
    for neighbour in [0, 2, 3] {
        for field in fields.iter().flatten() {
            field.publish_builder_band(neighbour);
        }
    }
    assert!(
        !plan.sources_settled(band, &fields),
        "neighbour bands never admit a band"
    );
    let (last, first) = reads.split_last().unwrap();
    for &(slot, read) in first {
        fields[slot].as_ref().unwrap().publish_builder_band(read);
    }
    assert!(
        !plan.sources_settled(band, &fields),
        "one reference band is still owed"
    );
    fields[last.0]
        .as_ref()
        .unwrap()
        .publish_builder_band(last.1);
    assert!(plan.sources_settled(band, &fields));
}

#[test]
fn pooled_temporal_motion_field_recycles_across_threads() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let pool = Arc::clone(buffers.temporal_cells());
    let first = TemporalMotionField::new_with_metadata_in(
        32,
        32,
        true,
        (128, 128),
        &[Some(1)],
        Some(Arc::clone(&pool)),
    )
    .unwrap();
    let ptr = first.contiguous_cells().as_ptr();
    std::thread::spawn(move || drop(first)).join().unwrap();
    let second =
        TemporalMotionField::new_with_metadata_in(32, 32, true, (128, 128), &[Some(2)], Some(pool))
            .unwrap();
    assert_eq!(second.contiguous_cells().as_ptr(), ptr);
}

#[test]
fn banded_trajectory_scratch_and_fields_return_to_decode_buffers() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let layout = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut context = TemporalMvContext::empty();
    context.set_decode_buffers(&buffers);
    let plan = context
        .begin_banded_refresh(
            layout,
            1,
            TemporalProjectionConfig {
                frame_size: (128, 128),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory: true,
                reduced: false,
                bru_ref: None,
            },
            &[0],
            &ref_state(&[true], &[0]),
            &[None],
            &[None],
            None,
            false,
            false,
        )
        .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        plan.project(backend, &context, 0, |_, _| None)
    })
    .unwrap();

    let guard = context.acquire_band_trajectories(0);
    assert!(guard.view().band_trajectories().is_some());
    guard.retain();

    let guard = context.acquire_band_trajectories(0);
    let fields_ptr = guard.view().band_trajectories().unwrap().cells_ptr();
    drop(guard);
    assert!(
        context
            .acquire_band_trajectories(0)
            .view()
            .band_trajectories()
            .is_none()
    );

    crate::test_support::with_auto_backend!(backend => {
        plan.project(backend, &context, 1, |_, _| None)
    })
    .unwrap();
    let second_guard = context.acquire_band_trajectories(1);
    assert_eq!(
        second_guard.view().band_trajectories().unwrap().cells_ptr(),
        fields_ptr
    );
}

#[test]
fn temporal_motion_field_retire_bands_recycles_without_double_recycle_on_drop() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let pool = Arc::clone(buffers.temporal_cells());
    let mut fields: Vec<_> = (0..32)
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
    let addresses: Vec<_> = fields
        .iter()
        .map(|field| field.contiguous_cells().as_ptr())
        .collect();
    for field in &mut fields {
        field.retire_bands();
    }
    for address in addresses.into_iter().rev() {
        let recycled = pool.lock().pop().unwrap();
        assert_eq!(recycled.as_ptr(), address);
    }
    assert!(pool.lock().is_empty());
    drop(fields);
    assert!(pool.lock().is_empty());
}

#[test]
fn banded_projection_returns_scratch_and_fields_on_error() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let layout = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut context = TemporalMvContext::empty();
    context.set_decode_buffers(&buffers);
    let source = TemporalMotionField::metadata_only(layout, true, (128, 128), &[Some(1)]);
    let other = TemporalMotionField::metadata_only(layout, true, (128, 128), &[Some(3)]);
    let metadata = [Some(source.metadata()), Some(other.metadata())];
    let plan = context
        .begin_banded_refresh(
            layout,
            2,
            TemporalProjectionConfig {
                frame_size: (128, 128),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory: true,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1],
            &ref_state(&[true, true], &[3, 1]),
            &metadata,
            &[Some(layout), Some(layout)],
            None,
            false,
            false,
        )
        .unwrap();
    let result = crate::test_support::with_auto_backend!(backend => {
        plan.project(backend, &context, 0, |_, _| None)
    });
    assert!(result.is_err());
    assert!(buffers.take_trajectory_fields().is_some());
    assert!(buffers.take_trajectory_scratch().positions.capacity() > 0);
}

#[test]
fn temporal_mv_view_uses_none_trajectory_mode_when_trajectories_disabled() {
    let layout = MotionFieldLayout::new(32, 32, 16).unwrap();
    let mut context = TemporalMvContext::empty();
    let plan = context
        .begin_banded_refresh(
            layout,
            1,
            TemporalProjectionConfig {
                frame_size: (128, 128),
                step: 1,
                unit_size8: 8,
                enable_tip: false,
                enable_trajectory: false,
                reduced: false,
                bru_ref: None,
            },
            &[0],
            &ref_state(&[true], &[0]),
            &[None],
            &[None],
            None,
            false,
            false,
        )
        .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        plan.project(backend, &context, 0, |_, _| None)
    })
    .unwrap();
    let guard = context.acquire_band_trajectories(0);
    let view = guard.view();
    assert!(matches!(view.trajectories, TrajectoryView::None));
    assert!(view.band_trajectories().is_none());
    assert!(view.trajectory_cell(0, 0, 0).is_none());
}

#[test]
fn trajectory_scratch_reset_preserves_length_across_short_band() {
    let mut scratch = OwnedTrajectoryScratch::default();
    scratch.reset(32, 2).unwrap();
    let full_len = scratch.positions.len();
    let full_cap = scratch.positions.capacity();
    assert_eq!(full_len, 64);

    scratch.reset(8, 2).unwrap();
    assert_eq!(scratch.positions.len(), full_len);
    assert_eq!(scratch.positions.capacity(), full_cap);

    scratch.reset(32, 2).unwrap();
    assert_eq!(scratch.positions.len(), full_len);
    assert_eq!(scratch.positions.capacity(), full_cap);

    let mut band = OwnedTrajectoryBand::new(8, 2, 1, 1, 1, 1, 8, None, &mut scratch).unwrap();
    let view = band.as_band();
    assert_eq!(view.position_slots_len(), 8);
    assert!(view.slot(1, 0) >= view.position_slots_len());
}
