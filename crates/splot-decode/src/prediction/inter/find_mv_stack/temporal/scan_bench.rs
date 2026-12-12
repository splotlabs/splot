// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{
    CompressedTemporalMv, ProjectedTemporalMotionField, TemporalMotionCell, TemporalMotionField,
    TrajectoryState, project_tmvp_mv, sampled_temporal_position, uncompress_tmvp_mv,
};
use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use std::hint::black_box;

const WIDTH: usize = 128;
const HEIGHT: usize = 16;
const DIMENSIONS: (usize, usize) = (HEIGHT * 2, WIDTH * 2);

fn cell(i: usize) -> TemporalMotionCell {
    TemporalMotionCell {
        ref_indices: [[0, 1, 2, 255][(i / 2) % 4]; 2],
        mvs: [CompressedTemporalMv {
            row: (i % 5) as i8 - 2,
            col: (i % 7) as i8 - 3,
        }; 2],
    }
}

fn project_field(source: &TemporalMotionField, prepared: &TemporalProjectionSource) {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let input_digest = fingerprint(
        (0..HEIGHT).flat_map(|y| source.row(y).unwrap().as_flattened().iter().copied()),
    );
    let initial = || {
        (
            ProjectedTemporalMotionField::new(DIMENSIONS.0, DIMENSIONS.1).unwrap(),
            TrajectoryState::new(DIMENSIONS, 4, 1, 8).unwrap(),
        )
    };
    for (tracked, reset, name) in [
        (true, false, "project-tracked-with-reset"),
        (false, false, "project-untracked-with-reset"),
        (true, true, "tracked-reset-only"),
        (false, true, "untracked-reset-only"),
    ] {
        let label = format!("temporal/{name}/128x16");
        let desc = format!(
            r#"{{"version":1,"operation":"temporal.field","shape":[128,16],"step":1,"unit":8,"tracked":{tracked},"reset_only":{reset},"source_hint":9,"current_hint":7,"source_reference_hints":[3,6,12,9],"target_reference_hints":[9,3,12,6],"samples_per_call":2048,"parity":true}}"#
        );
        let id = format!(
            "temporal.project-field.tracked-{tracked}.{}",
            backend.kind()
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &desc,
            input_fingerprint: input_digest,
            implementation: if reset { "copy-only" } else { &id },
            source: if reset {
                KernelSource::Control
            } else {
                KernelSource::Composite
            },
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: !reset,
        };
        let mut state = initial();
        state.0.cells.fill(ProjectedTemporalMotionCell::new(
            true,
            MotionVector::ZERO,
            9,
        ));
        let mut lanes = ChunkLanes::default();
        checked_case(
            &label,
            &fixture,
            &mut state,
            |(output, history)| {
                output.reset(DIMENSIONS.0, DIMENSIONS.1).unwrap();
                if tracked {
                    history.reset(DIMENSIONS, 4, 1, 8).unwrap();
                    history.scratch.reset(WIDTH * HEIGHT, 4).unwrap();
                }
                if !reset {
                    let mut band = tracked.then(|| history.whole_band().unwrap());
                    project_temporal_motion_field(
                        backend,
                        &mut lanes,
                        prepared,
                        black_box(source),
                        0..HEIGHT,
                        (1, 8),
                        band.as_mut().map(|b| (b, true)),
                        &mut output.bands(HEIGHT).next().unwrap(),
                    );
                }
            },
            |(got, history), ()| {
                let (mut output, _) = initial();
                let mut expected = vec![[None; 4]; WIDTH * HEIGHT];
                if !reset {
                    for y in 0..HEIGHT {
                        for x in 0..WIDTH {
                            let input = cell(y * WIDTH + x);
                            let (distance, end) = match input.ref_indices[0] {
                                0 => (6, 1),
                                1 => (3, 3),
                                _ => continue,
                            };
                            let mv = uncompress_tmvp_mv(input.mvs[0]);
                            let projected = project_tmvp_mv(mv, 2, distance);
                            assert_eq!(
                                sampled_temporal_position(y, x, projected, 1, 8, (WIDTH, HEIGHT)),
                                Some((y, x))
                            );
                            output.cells[y * WIDTH + x] =
                                ProjectedTemporalMotionCell::new(true, mv, distance);
                            if tracked {
                                expected[y * WIDTH + x][0] = Some(MotionVector {
                                    row: -projected.row,
                                    col: -projected.col,
                                });
                                expected[y * WIDTH + x][end] =
                                    Some(project_tmvp_mv(mv, distance - 2, distance));
                            }
                        }
                    }
                }
                assert_eq!(got, &output, "{label} published field");
                assert_eq!(history.scratch.epoch, u8::from(tracked), "{label} epoch");
                assert_eq!(
                    history.scratch.positions.len(),
                    if tracked { WIDTH * HEIGHT * 4 } else { 0 },
                    "{label} scratch extent"
                );
                for (i, refs) in expected.iter().enumerate() {
                    let (y, x) = (i / WIDTH, i % WIDTH);
                    for (reference, &mv) in refs.iter().enumerate() {
                        assert_eq!(
                            history.trajectory_cell(reference, y, x),
                            mv,
                            "{label} motion ({reference},{y},{x})"
                        );
                        if tracked {
                            let slot = history.scratch.positions[reference * WIDTH * HEIGHT + i];
                            let phase = x / 8 % 3;
                            let positions = core::array::from_fn(|j| {
                                (mv.is_some() && j == phase).then_some((y, x))
                            });
                            assert_eq!(
                                slot.phase_positions(history.scratch.epoch, WIDTH),
                                positions,
                                "{label} phase ({reference},{y},{x})"
                            );
                        }
                    }
                }
            },
        );
    }
}

fn chunk_case<S: Simd, const TRACKED: bool>(
    simd: S,
    prepared: &TemporalProjectionSource,
    step: usize,
    count: usize,
    policy: &str,
    resolved: splot_core::simd::ResolvedBackend,
) {
    let tracked = TRACKED;
    let suffix = if count == CHUNK { "" } else { "/partial" };
    let label = format!("temporal/chunk/step{step}/tracked={tracked}{suffix}");
    let band = BandGeometry {
        row_base: 0,
        width8: WIDTH,
        height8: HEIGHT,
        cells: WIDTH * HEIGHT,
        unit_size8: 8,
        col_offset8: if step == 1 { 4 } else { 8 },
        reference_count: 4,
    };
    let geometry = LaneGeometry::new(
        step,
        8,
        &ProjectedFieldBand {
            cells: &mut [],
            width8: WIDTH,
            height8: HEIGHT,
            row_base: 0,
        },
        tracked.then_some(band),
        tracked,
    )
    .unwrap();
    let tables = TargetTables::new(simd, prepared, if tracked { 4 } else { 0 });
    let mut stored: Vec<_> = (0..count * step).map(|i| cell(i).store()).collect();
    if count != CHUNK {
        stored[0][1] = 127;
        stored[step][2] = 128;
    }
    let id = format!(
        "temporal.chunk.tracked-{tracked}.step{step}.{}",
        resolved.backend().kind()
    );
    let descriptor = format!(
        r#"{{"version":1,"operation":"temporal.chunk","step":{step},"unit":8,"origin":[32,8],"frame":[128,16],"tracked":{tracked},"samples_per_call":{count},"parity":true}}"#
    );
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(stored.as_flattened().iter().copied()),
        implementation: &id,
        source: KernelSource::Composite,
        requested_policy: policy,
        resolved_backend: resolved.name(),
        production_dispatch: false,
    };
    checked_case(
        &label,
        &fixture,
        &mut ChunkLanes::default(),
        |lanes| {
            simd.vectorize(
                #[inline(always)]
                || {
                    chunk_lanes::<_, TRACKED>(
                        lanes,
                        black_box(&stored),
                        0,
                        &tables,
                        8,
                        32,
                        geometry,
                    )
                    .unwrap()
                },
            )
        },
        |lanes, walk| {
            tests::check_chunk::<TRACKED>(
                (lanes, walk),
                stored.iter().copied().map(TemporalMotionCell::load),
                0,
                [8, 32],
                step,
                (band, 0),
                |reference, mv| {
                    let projected = match reference {
                        0 => Some(project_tmvp_mv(mv, 2, 6)),
                        1 => Some(project_tmvp_mv(mv, 2, 3)),
                        _ => None,
                    };
                    (projected, reference <= 2)
                },
            );
        },
    );
}

pub(super) fn temporal_chunk() {
    let mut source = TemporalMotionField::new(DIMENSIONS.0, DIMENSIONS.1).unwrap();
    source.set_reference_metadata(
        true,
        (WIDTH * 8, HEIGHT * 8),
        &[Some(3), Some(6), Some(12), Some(9)],
    );
    let prepared = TemporalProjectionSource::new(
        &source.metadata(),
        source.layout(),
        9,
        7,
        0,
        0,
        Some(1),
        &[Some(9), Some(3), Some(12), Some(6)],
    )
    .unwrap();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            source.set_cell(y, x, cell(y * WIDTH + x));
        }
    }
    project_field(&source, &prepared);
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    for step in [1, 2] {
        for count in [CHUNK, 13] {
            splot_core::with_simd!(resolved.backend(), simd => {
                chunk_case::<_, true>(simd, &prepared, step, count, policy.as_str(), resolved);
                chunk_case::<_, false>(simd, &prepared, step, count, policy.as_str(), resolved);
            });
        }
    }
}

pub(super) fn components<S: Simd>(
    simd: S,
    policy: &str,
    resolved: splot_core::simd::ResolvedBackend,
) {
    let source = match resolved.backend().kind() {
        splot_core::simd::SelectedBackend::Fallback => KernelSource::Scalar,
        isa => KernelSource::GenericSimd(isa.as_str()),
    };
    let window = Window(core::array::from_fn(|i| (i * 197 + 31) as u8));
    for step in [1, 2] {
        let label = format!("temporal/deinterleave/step{step}");
        let id = format!(
            "temporal.deinterleave.step{step}.{}",
            resolved.backend().kind()
        );
        let descriptor = format!(
            r#"{{"version":1,"operation":"temporal.deinterleave","step":{step},"group":0,"cell_bytes":6,"samples_per_call":16,"parity":true}}"#
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(window.0),
            implementation: &id,
            source,
            requested_policy: policy,
            resolved_backend: resolved.name(),
            production_dispatch: false,
        };
        checked_case(
            &label,
            &fixture,
            &mut (),
            |()| deinterleave(simd, black_box(&window), 0, step).unwrap(),
            |(), got| {
                for (i, column) in got.into_iter().enumerate() {
                    assert_eq!(
                        column.to_array(),
                        core::array::from_fn(|lane| window.0[lane * step * 6 + i]),
                        "{label}"
                    );
                }
            },
        );
    }
    let bytes = u8x16::from_slice(simd, &window.0[..16]);
    let factor = Lanes::splat(simd, 239);
    let id = format!("temporal.project-component.{}", resolved.backend().kind());
    let label = "temporal/project-component/16";
    let fixture = Fixture {
        workload_id: label,
        descriptor: r#"{"version":1,"operation":"temporal.project-component","factor":239,"samples_per_call":16,"parity":true}"#,
        input_fingerprint: fingerprint(window.0[..16].iter().copied().chain(239i32.to_le_bytes())),
        implementation: &id,
        source,
        requested_policy: policy,
        resolved_backend: resolved.name(),
        production_dispatch: false,
    };
    checked_case(
        label,
        &fixture,
        &mut (),
        |()| {
            project(
                decompress(widen_i8(simd, black_box(bytes))),
                black_box(factor),
            )
        },
        |(), got| {
            let expected = core::array::from_fn(|lane| {
                project_component(
                    super::super::uncompress_tmvp_component(i32::from(window.0[lane] as i8)),
                    239,
                )
            });
            assert_eq!(got.to_array(), expected, "{label}");
        },
    );
}
