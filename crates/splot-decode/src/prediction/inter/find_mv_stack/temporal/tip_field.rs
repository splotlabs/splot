// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.10.4 TIP motion field: the projected field scaled to the TIP pair, hole-filled and averaged inside each TMVP unit.

use fearless_simd::{Simd, i32x8, i32x16, prelude::*};

use super::{
    DIV_MULT, MAX_FRAME_DISTANCE, ProjectedTemporalMotionCell, ProjectedTemporalMotionField,
    REFMVS_LIMIT, TipReferencePair, fill_temporal_sampling_gaps,
};

const MAX_TIP_UNIT8: usize = 16;
const TIP_GRID: usize = MAX_TIP_UNIT8 + 2;
type TipRow<S, const C: usize> = [i32x8<S>; C];
type TipPlanes = [[i32; TIP_GRID * TIP_GRID]; 3];
pub(super) const TIP_AVERAGE_WEIGHTS: [i32; 6] = [0, 65_536, 32_768, 21_845, 16_384, 13_107];

fms_fns! {
    pub(super) fn prepare_tip_field(backend: splot_core::simd::SimdBackend, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, step: usize, unit: usize, holes: bool) -> crate::Result<()> => {
        splot_core::with_simd!(backend, simd => match step {
            1 if unit <= 8 => prepare_tip_units::<_, 1, 1>(simd, field, references, unit, holes),
            1 => prepare_tip_units::<_, 2, 1>(simd, field, references, unit, holes),
            2 => prepare_tip_units::<_, 1, 2>(simd, field, references, unit, holes),
            _ => Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()),
        })?;
        fill_temporal_sampling_gaps(field, step, unit);
        Ok(())
    };

    #[inline(never)]
    fn prepare_tip_units[S: Simd, const C: usize, const STEP: usize](simd: S, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, unit: usize, fill_holes: bool) -> crate::Result<()> => splot_core::in_scope!(simd, {
        let (width8, height8) = (field.width8, field.height8);
        if unit == 0 || !unit.is_multiple_of(STEP) || unit > 8 * C * STEP || 8 * C > MAX_TIP_UNIT8 || width8.checked_mul(height8) != Some(field.cells.len()) {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let (num, offset, splat) = (references.ref_offset.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE), references.ref_offset as i16, |v: i32| i32x8::splat(simd, v));
        let limit = splat(REFMVS_LIMIT);
        let load = |plane: &[i32], at: usize| -> TipRow<S, C> {
            splot_core::simd::lanes_from_fn(#[inline(always)] |c| plane.get(at + 8 * c..).and_then(<[i32]>::first_chunk::<8>).map_or(splat(0), |l| i32x8::from_slice(simd, l)))
        };
        let store = |plane: &mut [i32], at: usize, row: TipRow<S, C>| {
            for (c, v) in row.into_iter().enumerate() {
                if let Some(s) = plane.get_mut(at + 8 * c..).and_then(<[i32]>::first_chunk_mut::<8>) { v.store_array(s); }
            }
        };
        let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
        for by in (0..height8).step_by(unit) {
            let urows = (height8 - by).min(unit);
            for bx in (0..width8).step_by(unit) {
                let ucols = (width8 - bx).min(unit);
                let (rows, cols, mut counts) = (urows.div_ceil(STEP), ucols.div_ceil(STEP), [splat(0); C]);
                for y in 0..rows {
                    let start = (by + y * STEP) * width8 + bx;
                    let mut lanes = [[0; MAX_TIP_UNIT8]; 4];
                    for (lane, cell) in field.cells[start..start + ucols].iter().step_by(STEP).enumerate() {
                        (lanes[0][lane], lanes[1][lane], lanes[2][lane], lanes[3][lane]) = (i32::from(cell.valid), i32::from(cell.mv[0]), i32::from(cell.mv[1]), DIV_MULT[cell.ref_offset().clamp(0, MAX_FRAME_DISTANCE) as usize]);
                    }
                    let [valid, mv_row, mv_col, div] = lanes.each_ref().map(|l| load(l, 0));
                    for (cnt, ch) in counts.iter_mut().zip(valid) { *cnt += ch; }
                    let scale = |mv: TipRow<S, C>| -> TipRow<S, C> {
                        splot_core::simd::lanes_from_fn(#[inline(always)] |c| {
                            let s = mv[c] * div[c];
                            let neg = (s * splat(num.signum())) >> 31;
                            let prod = (s >> 14) * splat(num) + (((s & splat(0x3fff)) * splat(num) + splat(1 << 13) + neg) >> 14);
                            prod.max(-limit).min(limit) & -valid[c]
                        })
                    };
                    let at = (y + 1) * TIP_GRID + 1;
                    for (p, v) in planes.iter_mut().zip([valid, scale(mv_row), scale(mv_col)]) { store(p, at, v); }
                }
                let below = (rows + 1) * TIP_GRID + 1;
                for p in &mut planes { p[below..below + 8 * C].fill(0); }
                let valid_count = counts.into_iter().fold(splat(0), |a, b| a + b).reduce_sum();
                if fill_holes && valid_count != 0 && valid_count != (rows * cols) as i32 { fill_tip_holes(simd, &mut planes, rows, cols); }
                for y in 0..urows {
                    let start = (by + y) * width8 + bx;
                    let cells = &mut field.cells[start..start + ucols];
                    if !y.is_multiple_of(STEP) { cells.fill(ProjectedTemporalMotionCell::default()); continue; }
                    let at = (y / STEP + 1) * TIP_GRID + 1;
                    let rows = if fill_holes {
                        let cross = {
                            #[inline(always)]
                            |p: &[i32]| -> TipRow<S, C> {
                                let [ctr, up, left, down, right] = [at, at - TIP_GRID, at - 1, at + TIP_GRID, at + 1].map(|a| load(p, a));
                                splot_core::simd::lanes_from_fn(#[inline(always)] |i| ctr[i] + up[i] + left[i] + down[i] + right[i])
                            }
                        };
                        let count = cross(&planes[0]);
                        let weight: TipRow<S, C> = splot_core::simd::lanes_from_fn(#[inline(always)] |c| {
                            TIP_AVERAGE_WEIGHTS.iter().enumerate().skip(1).fold(splat(0), |w, (i, &v)| count[c].simd_eq(splat(i as i32)).select(splat(v), w))
                        });
                        let avg = |p: &[i32]| -> TipRow<S, C> {
                            let s = cross(p);
                            splot_core::simd::lanes_from_fn(#[inline(always)] |i| round2_signed(s[i] * weight[i], 16))
                        };
                        [count, avg(&planes[1]), avg(&planes[2])]
                    } else { [load(&planes[0], at), load(&planes[1], at), load(&planes[2], at)] };
                    let [valid, mv_row, mv_col] = rows.map(|r| { let mut l = [0; MAX_TIP_UNIT8]; store(&mut l, 0, r); l });
                    if STEP > 1 { cells.fill(ProjectedTemporalMotionCell::default()); }
                    for (lane, cell) in cells.iter_mut().step_by(STEP).enumerate() {
                        let v = valid[lane] != 0;
                        *cell = ProjectedTemporalMotionCell { valid: v, ref_offset: if v || !fill_holes { offset } else { 0 }, mv: [mv_row[lane] as i16, mv_col[lane] as i16] };
                    }
                }
            }
        }
        Ok(())
    });

    #[inline(always)]
    fn round2_signed[S: Simd](value: i32x8<S>, shift: u32) -> i32x8<S> => (value + (1 << (shift - 1)) + (value >> 31)) >> shift;

    fn fill_tip_holes[S: Simd](simd: S, planes: &mut TipPlanes, rows: usize, cols: usize) => splot_core::in_scope!(simd, {
        let zero = i32x16::splat(simd, 0);
        let inside = i32x16::load_array(simd, core::array::from_fn(|l| l as i32)).simd_lt(i32x16::splat(simd, cols as i32));
        let pick = { #[inline(always)] |a: i32x16<S>, b: i32x16<S>| a.simd_ne(zero).select(a, b) };
        let load = {
            #[inline(always)]
            |planes: &TipPlanes, at: usize| {
                let lanes = { #[inline(always)] |p: &[i32; TIP_GRID * TIP_GRID]| p.get(at..).and_then(<[i32]>::first_chunk::<MAX_TIP_UNIT8>).map_or(zero, |l| i32x16::from_slice(simd, l)) };
                let [v, r, c] = [lanes(&planes[0]), lanes(&planes[1]), lanes(&planes[2])];
                (r << 20) | ((c & 0xfff) << 8) | v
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
            if row > 1 { store_tip_lanes(planes, at - TIP_GRID, pick(held_above, swept)); }
            (swept_above, held_above) = (swept, held);
        }
        store_tip_lanes(planes, rows * TIP_GRID + 1, held_above);
    });

    #[inline(always)]
    fn store_tip_lanes[S: Simd](planes: &mut TipPlanes, at: usize, packed: i32x16<S>) => {
        for (p, v) in planes.iter_mut().zip([packed & 1, packed >> 20, (packed << 12) >> 20]) {
            if let Some(s) = p.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<MAX_TIP_UNIT8>) { v.store_array(s); }
        }
    };
}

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
