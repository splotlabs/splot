// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.10.4 TIP motion field: the projected field scaled to the TIP pair, hole-filled and averaged inside each TMVP unit.

use fearless_simd::{Simd, i32x8, i32x16, prelude::*};

use super::{
    DIV_MULT, MAX_FRAME_DISTANCE, ProjectedTemporalMotionCell, ProjectedTemporalMotionField,
    REFMVS_LIMIT, TipReferencePair, fill_temporal_sampling_gaps,
};

pub(super) fn prepare_tip_field(
    backend: splot_core::simd::SimdBackend,
    field: &mut ProjectedTemporalMotionField,
    references: TipReferencePair,
    projection_step: usize,
    tmvp_unit_size8: usize,
    fill_holes: bool,
) -> crate::Result<()> {
    let (unit, holes) = (tmvp_unit_size8, fill_holes);
    splot_core::with_simd!(backend, simd => match projection_step {
        1 if unit <= 8 => prepare_tip_units::<_, 1, 1>(simd, field, references, unit, holes),
        1 => prepare_tip_units::<_, 2, 1>(simd, field, references, unit, holes),
        2 => prepare_tip_units::<_, 1, 2>(simd, field, references, unit, holes),
        _ => Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()),
    })?;
    fill_temporal_sampling_gaps(field, projection_step, tmvp_unit_size8);
    Ok(())
}

const MAX_TIP_UNIT8: usize = 16;
const TIP_GRID: usize = MAX_TIP_UNIT8 + 2;

type TipRow<S, const C: usize> = [i32x8<S>; C];

type TipPlanes = [[i32; TIP_GRID * TIP_GRID]; 3];

#[inline(never)]
fn prepare_tip_units<S: Simd, const C: usize, const STEP: usize>(
    simd: S,
    field: &mut ProjectedTemporalMotionField,
    references: TipReferencePair,
    unit: usize,
    fill_holes: bool,
) -> crate::Result<()> {
    splot_core::in_scope!(simd, {
        let (width8, height8) = (field.width8, field.height8);
        if unit == 0
            || !unit.is_multiple_of(STEP)
            || unit > 8 * C * STEP
            || 8 * C > MAX_TIP_UNIT8
            || width8.checked_mul(height8) != Some(field.cells.len())
        {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let numerator = references
            .ref_offset
            .clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE);
        let offset = references.ref_offset as i16;
        let splat = |value: i32| i32x8::splat(simd, value);
        let limit = splat(REFMVS_LIMIT);
        let vector = |lanes: &[i32], at: usize| {
            lanes
                .get(at..)
                .and_then(<[i32]>::first_chunk::<8>)
                .map_or(splat(0), |lanes| i32x8::from_slice(simd, lanes))
        };
        let load = |plane: &[i32], at: usize| -> TipRow<S, C> {
            splot_core::simd::lanes_from_fn(
                #[inline(always)]
                |chunk| vector(plane, at + 8 * chunk),
            )
        };
        let store = |plane: &mut [i32], at: usize, row: TipRow<S, C>| {
            for (chunk, value) in row.into_iter().enumerate() {
                if let Some(slot) = plane
                    .get_mut(at + 8 * chunk..)
                    .and_then(<[i32]>::first_chunk_mut::<8>)
                {
                    value.store_array(slot);
                }
            }
        };
        let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
        for block_y in (0..height8).step_by(unit) {
            let unit_rows = (height8 - block_y).min(unit);
            for block_x in (0..width8).step_by(unit) {
                let unit_cols = (width8 - block_x).min(unit);
                let (rows, cols) = (unit_rows.div_ceil(STEP), unit_cols.div_ceil(STEP));
                let mut counts = [splat(0); C];
                for y in 0..rows {
                    let start = (block_y + y * STEP) * width8 + block_x;
                    let cells = field.cells[start..start + unit_cols].iter().step_by(STEP);
                    let mut lanes = [[0; MAX_TIP_UNIT8]; 4];
                    for (lane, cell) in cells.enumerate() {
                        let denominator = cell.ref_offset().clamp(0, MAX_FRAME_DISTANCE) as usize;
                        lanes[0][lane] = i32::from(cell.valid);
                        lanes[1][lane] = i32::from(cell.mv[0]);
                        lanes[2][lane] = i32::from(cell.mv[1]);
                        lanes[3][lane] = DIV_MULT[denominator];
                    }
                    let [valid, mv_row, mv_col, divisor] = [
                        load(&lanes[0], 0),
                        load(&lanes[1], 0),
                        load(&lanes[2], 0),
                        load(&lanes[3], 0),
                    ];
                    for (count, chunk) in counts.iter_mut().zip(valid) {
                        *count += chunk;
                    }
                    let scale = |mv: TipRow<S, C>| -> TipRow<S, C> {
                        splot_core::simd::lanes_from_fn(
                            #[inline(always)]
                            |chunk| {
                                let scaled = mv[chunk] * divisor[chunk];
                                let negative = (scaled * splat(numerator.signum())) >> 31;
                                let low = (scaled & splat(0x3fff)) * splat(numerator);
                                let product = (scaled >> 14) * splat(numerator)
                                    + ((low + splat(1 << 13) + negative) >> 14);
                                product.max(-limit).min(limit) & -valid[chunk]
                            },
                        )
                    };
                    let scaled = [valid, scale(mv_row), scale(mv_col)];
                    let at = (y + 1) * TIP_GRID + 1;
                    for (plane, value) in planes.iter_mut().zip(scaled) {
                        store(plane, at, value);
                    }
                }
                let below = (rows + 1) * TIP_GRID + 1;
                for plane in &mut planes {
                    plane[below..below + 8 * C].fill(0);
                }
                let mut valid_total = splat(0);
                for count in counts {
                    valid_total += count;
                }
                let valid_count = valid_total.reduce_sum();
                if fill_holes && valid_count != 0 && valid_count != (rows * cols) as i32 {
                    fill_tip_holes(simd, &mut planes, rows, cols);
                }
                for y in 0..unit_rows {
                    let start = (block_y + y) * width8 + block_x;
                    let cells = &mut field.cells[start..start + unit_cols];
                    if !y.is_multiple_of(STEP) {
                        cells.fill(ProjectedTemporalMotionCell::default());
                        continue;
                    }
                    let at = (y / STEP + 1) * TIP_GRID + 1;
                    let rows = if fill_holes {
                        let cross = {
                            #[inline(always)]
                            |plane: &[i32]| -> TipRow<S, C> {
                                let [c, up, left, down, right] = [
                                    load(plane, at),
                                    load(plane, at - TIP_GRID),
                                    load(plane, at - 1),
                                    load(plane, at + TIP_GRID),
                                    load(plane, at + 1),
                                ];
                                splot_core::simd::lanes_from_fn(
                                    #[inline(always)]
                                    |i| c[i] + up[i] + left[i] + down[i] + right[i],
                                )
                            }
                        };
                        let count = cross(&planes[0]);
                        let weight: TipRow<S, C> = splot_core::simd::lanes_from_fn(
                            #[inline(always)]
                            |chunk| {
                                let mut weight = splat(0);
                                for (index, &value) in
                                    TIP_AVERAGE_WEIGHTS.iter().enumerate().skip(1)
                                {
                                    weight = count[chunk]
                                        .simd_eq(splat(index as i32))
                                        .select(splat(value), weight);
                                }
                                weight
                            },
                        );
                        let average = |plane: &[i32]| -> TipRow<S, C> {
                            let sum = cross(plane);
                            splot_core::simd::lanes_from_fn(
                                #[inline(always)]
                                |i| round2_signed(sum[i] * weight[i], 16),
                            )
                        };
                        [count, average(&planes[1]), average(&planes[2])]
                    } else {
                        [
                            load(&planes[0], at),
                            load(&planes[1], at),
                            load(&planes[2], at),
                        ]
                    };
                    let unpack = |row: TipRow<S, C>| {
                        let mut lanes = [0; MAX_TIP_UNIT8];
                        store(&mut lanes, 0, row);
                        lanes
                    };
                    let [valid, mv_row, mv_col] =
                        [unpack(rows[0]), unpack(rows[1]), unpack(rows[2])];
                    if STEP > 1 {
                        cells.fill(ProjectedTemporalMotionCell::default());
                    }
                    for (lane, cell) in cells.iter_mut().step_by(STEP).enumerate() {
                        let valid = valid[lane] != 0;
                        *cell = ProjectedTemporalMotionCell {
                            valid,
                            ref_offset: if valid || !fill_holes { offset } else { 0 },
                            mv: [mv_row[lane] as i16, mv_col[lane] as i16],
                        };
                    }
                }
            }
        }
        Ok(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn round2_signed<S: Simd>(value: i32x8<S>, shift: u32) -> i32x8<S> {
    (value + (1 << (shift - 1)) + (value >> 31)) >> shift
}

fn fill_tip_holes<S: Simd>(simd: S, planes: &mut TipPlanes, rows: usize, cols: usize) {
    splot_core::in_scope!(simd, {
        let zero = i32x16::splat(simd, 0);
        let lane = i32x16::load_array(simd, core::array::from_fn(|lane| lane as i32));
        let inside = lane.simd_lt(i32x16::splat(simd, cols as i32));
        let pick = {
            #[inline(always)]
            |a: i32x16<S>, b: i32x16<S>| a.simd_ne(zero).select(a, b)
        };
        let load = {
            #[inline(always)]
            |planes: &TipPlanes, at: usize| {
                let lanes = {
                    #[inline(always)]
                    |plane: &[i32; TIP_GRID * TIP_GRID]| match plane
                        .get(at..)
                        .and_then(<[i32]>::first_chunk::<MAX_TIP_UNIT8>)
                    {
                        Some(lanes) => i32x16::from_slice(simd, lanes),
                        None => zero,
                    }
                };
                let [valid, row, col] = [lanes(&planes[0]), lanes(&planes[1]), lanes(&planes[2])];
                (row << 20) | ((col & 0xfff) << 8) | valid
            }
        };
        let (mut swept_above, mut held_above) = (zero, zero);
        for row in 1..=rows {
            let at = row * TIP_GRID + 1;
            let own = pick(load(planes, at), swept_above);
            let mut swept = own;
            if (own.simd_eq(zero) & inside).any_true() {
                swept = pick(swept, zero.slide::<15>(swept));
                swept = pick(swept, zero.slide::<14>(swept));
                swept = pick(swept, zero.slide::<12>(swept));
                swept = inside.select(pick(swept, zero.slide::<8>(swept)), zero);
            }
            let held = pick(swept, own.slide::<1>(zero));
            if row > 1 {
                store_tip_lanes(planes, at - TIP_GRID, pick(held_above, swept));
            }
            (swept_above, held_above) = (swept, held);
        }
        store_tip_lanes(planes, rows * TIP_GRID + 1, held_above);
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn store_tip_lanes<S: Simd>(planes: &mut TipPlanes, at: usize, packed: i32x16<S>) {
    let lanes = [packed & 1, packed >> 20, (packed << 12) >> 20];
    for (plane, value) in planes.iter_mut().zip(lanes) {
        if let Some(slot) = plane
            .get_mut(at..)
            .and_then(<[i32]>::first_chunk_mut::<MAX_TIP_UNIT8>)
        {
            value.store_array(slot);
        }
    }
}

pub(super) const TIP_AVERAGE_WEIGHTS: [i32; 6] = [0, 65_536, 32_768, 21_845, 16_384, 13_107];

#[cfg(test)]
mod tests {
    use super::*;

    /// The raster pass of § 7.10.3 as written, one sample at a time.
    pub(super) fn fill_tip_holes_scalar(planes: &mut TipPlanes, rows: usize, cols: usize) {
        for row in 1..=rows {
            for col in 1..=cols {
                let index = row * TIP_GRID + col;
                let source = planes.each_ref().map(|plane| plane[index]);
                let mut fill = |destination: usize| {
                    if planes[0][destination] == 0 {
                        for (plane, value) in planes.iter_mut().zip(source) {
                            plane[destination] = value;
                        }
                    }
                };
                if row > 1 {
                    fill(index - TIP_GRID);
                }
                if col > 1 {
                    fill(index - 1);
                }
                if row < rows {
                    fill(index + TIP_GRID);
                }
                if col < cols {
                    fill(index + 1);
                }
            }
        }
    }

    #[test]
    fn vector_hole_fill_matches_the_raster_pass_on_random_masks() {
        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 8
        };
        for case in 0..4000 {
            let rows = 1 + next() as usize % MAX_TIP_UNIT8;
            let cols = 1 + next() as usize % MAX_TIP_UNIT8;
            let density = [1, 2, 8, 30, 60][case % 5];
            let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
            for row in 1..=rows {
                for col in 1..=cols {
                    if (next() % 64) < density {
                        let at = row * TIP_GRID + col;
                        planes[0][at] = 1;
                        planes[1][at] = next() as i32 % 4095 - 2047;
                        planes[2][at] = [-2047, 2047, 0, 5][case % 4];
                    }
                }
            }
            let mut want = planes;
            fill_tip_holes_scalar(&mut want, rows, cols);
            crate::baseline_simd!(simd => fill_tip_holes(simd, &mut planes, rows, cols));
            assert!(planes == want, "case {case}: {rows}x{cols}");
        }
    }
    /// Lane scaling of every `i16` vector against the scalar § 7.9.2
    /// projection, clamped to `REFMVS_LIMIT`.
    #[test]
    fn tip_scaling_matches_the_scalar_projection_for_every_vector() {
        let mut state = 0x2545_f491u32;
        let next = |state: &mut u32| {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *state >> 8
        };
        let extremes = [i16::MIN, i16::MAX, -2048, 2048, 2047, -2047, 0, 1, -1];
        let component = |state: &mut u32| match next(state) % 3 {
            0 => extremes[next(state) as usize % extremes.len()],
            1 => (next(state) % 65_536) as u16 as i16,
            _ => (next(state) % 4097) as i16 - 2048,
        };
        for case in 0..400 {
            let ref_offset = next(&mut state) as i32 % 81 - 40;
            let references = TipReferencePair {
                past_ref: 0,
                future_ref: 1,
                past_offset: 0,
                future_offset: 0,
                ref_offset,
            };
            let cells: Vec<_> = (0..64)
                .map(|_| ProjectedTemporalMotionCell {
                    valid: next(&mut state) % 4 != 0,
                    ref_offset: (next(&mut state) % 40) as i16 - 4,
                    mv: [component(&mut state), component(&mut state)],
                })
                .collect();
            let mut field = ProjectedTemporalMotionField {
                width8: 8,
                height8: 8,
                cells: cells.clone(),
            };
            let prepared = crate::baseline_simd!(simd => prepare_tip_units::<_, 1, 1>(
                simd, &mut field, references, 8, false,
            ));
            assert!(prepared.is_ok(), "case {case}: {prepared:?}");
            for (index, (got, cell)) in field.cells.iter().zip(&cells).enumerate() {
                let want = if cell.valid {
                    let mv = super::super::project_tmvp_mv(
                        cell.mv(),
                        ref_offset,
                        i32::from(cell.ref_offset),
                    );
                    let clamp = |value: i32| value.clamp(-REFMVS_LIMIT, REFMVS_LIMIT) as i16;
                    [clamp(mv.row), clamp(mv.col)]
                } else {
                    [0, 0]
                };
                assert_eq!(got.mv, want, "case {case} cell {index} {cell:?}");
                assert_eq!(got.valid, cell.valid, "case {case} cell {index}");
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_holes() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let mut seed: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
    for y in 1..=MAX_TIP_UNIT8 {
        for x in 1..=MAX_TIP_UNIT8 {
            let at = y * TIP_GRID + x;
            if at.is_multiple_of(5) {
                seed[0][at] = 1;
                seed[1][at] = 23;
                seed[2][at] = -77;
            }
        }
    }
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let id = format!("tip.fill-holes.{}", backend.kind());
    for reset in [false, true] {
        let label = if reset {
            "tip/hole-fill-reset-only"
        } else {
            "tip/hole-fill-with-reset"
        };
        let descriptor = format!(
            r#"{{"version":1,"operation":"tip.fill-holes","reset_only":{reset},"shape":[16,16],"stride":{TIP_GRID},"sample_type":"i32","samples_per_call":256,"parity":true}}"#
        );
        let fixture = Fixture {
            workload_id: label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(seed.iter().flatten().flat_map(|x| x.to_le_bytes())),
            implementation: if reset { "copy-only" } else { &id },
            source: if reset {
                KernelSource::Control
            } else {
                KernelSource::Composite
            },
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: false,
        };
        let mut field = [[i32::MIN; TIP_GRID * TIP_GRID]; 3];
        let check = |got: &TipPlanes, ()| {
            let mut expected = seed;
            if !reset {
                tests::fill_tip_holes_scalar(&mut expected, MAX_TIP_UNIT8, MAX_TIP_UNIT8);
            }
            assert_eq!(got, &expected, "{label}");
        };
        splot_core::with_simd!(backend, simd => {
            checked_case(label, &fixture, &mut field, |field| {
                *field = *black_box(&seed);
                if !reset {
                    fill_tip_holes(simd, field, MAX_TIP_UNIT8, MAX_TIP_UNIT8);
                }
            }, check);
        });
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_prepare() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let references = TipReferencePair {
        past_ref: 0,
        future_ref: 1,
        past_offset: -2,
        future_offset: 2,
        ref_offset: 4,
    };
    for (width, height, suffix) in [(16, 16, ""), (13, 9, "/partial")] {
        let seed = ProjectedTemporalMotionField {
            width8: width,
            height8: height,
            cells: (0..(width * height) as i16)
                .map(|i| ProjectedTemporalMotionCell {
                    valid: i % 5 != 0,
                    ref_offset: 1 + i % 12,
                    mv: [(i * 13) % 512 - 256, (i * 19) % 512 - 256],
                })
                .collect(),
        };
        let digest = fingerprint(seed.cells.iter().flat_map(|cell| {
            [u8::from(cell.valid)]
                .into_iter()
                .chain(cell.ref_offset.to_le_bytes())
                .chain(cell.mv.into_iter().flat_map(i16::to_le_bytes))
        }));
        for (step, unit) in [(1, 8), (1, 16), (2, 16)] {
            for holes in [false, true] {
                for reset in [false, true] {
                    if reset && (holes || step != 1 || unit != 8) {
                        continue;
                    }
                    let label = if reset {
                        format!("tip/prepare-reset-only/{width}x{height}")
                    } else {
                        format!(
                            "tip/prepare-with-reset/step{step}/unit{unit}/holes={holes}{suffix}"
                        )
                    };
                    let route = format!("tip.prepare.step{step}.unit{unit}.{}", backend.kind());
                    let descriptor = format!(
                        r#"{{"version":1,"operation":"tip.prepare","shape":[{width},{height}],"step":{step},"unit":{unit},"holes":{holes},"reset_only":{reset},"ref_offset":4,"samples_per_call":{},"parity":true}}"#,
                        width * height
                    );
                    let fixture = Fixture {
                        workload_id: &label,
                        descriptor: &descriptor,
                        input_fingerprint: digest,
                        implementation: if reset { "copy-only" } else { &route },
                        source: if reset {
                            KernelSource::Control
                        } else {
                            KernelSource::Composite
                        },
                        requested_policy: policy.as_str(),
                        resolved_backend: resolved.name(),
                        production_dispatch: !reset,
                    };
                    let mut field = seed.clone();
                    field.cells.fill(ProjectedTemporalMotionCell::default());
                    checked_case(
                        &label,
                        &fixture,
                        &mut field,
                        |f| {
                            f.cells.copy_from_slice(black_box(&seed.cells));
                            if !reset {
                                prepare_tip_field(backend, f, references, step, unit, holes)
                                    .unwrap();
                            }
                        },
                        |got, ()| {
                            let mut expected = seed.clone();
                            if !reset {
                                super::tests::reference_prepare_tip_field(
                                    &mut expected,
                                    references,
                                    step,
                                    unit,
                                    holes,
                                );
                            }
                            assert_eq!(got, &expected, "{label}");
                        },
                    );
                }
            }
        }
    }
}
