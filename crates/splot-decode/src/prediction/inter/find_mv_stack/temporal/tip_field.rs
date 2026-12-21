// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.10.4 TIP motion field: the projected field scaled to the TIP pair, hole-filled and averaged inside each TMVP unit.

use fearless_simd::{Simd, f32x8, i32x8, i32x16, prelude::*};

use super::{
    MAX_FRAME_DISTANCE, PROJECTED_VALID, ProjectedTemporalMotionCell, ProjectedTemporalMotionField,
    REFMVS_LIMIT, TipReferencePair, fill_temporal_sampling_gaps,
};

const MAX_TIP_UNIT8: usize = 16;
const TIP_GRID: usize = MAX_TIP_UNIT8 + 2;
type TipRow<S, const C: usize> = [i32x8<S>; C];
type TipPlanes = [[i32; TIP_GRID * TIP_GRID]; 3];
pub(super) const TIP_AVERAGE_WEIGHTS: [i32; 6] = [0, 65_536, 32_768, 21_845, 16_384, 13_107];

fms_fns! {
    pub(super) fn prepare_tip_field(backend: splot_core::simd::SimdBackend, kernels: splot_recon::KernelSelection, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, step: usize, unit: usize, holes: bool) -> crate::Result<()> => {
        splot_core::with_simd!(backend, simd => match step {
            1 if unit <= 8 => prepare_tip_units::<_, 1, 1>(simd, kernels, field, references, unit, holes),
            1 => prepare_tip_units::<_, 2, 1>(simd, kernels, field, references, unit, holes),
            2 => prepare_tip_units::<_, 1, 2>(simd, kernels, field, references, unit, holes),
            _ => Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()),
        })?;
        fill_temporal_sampling_gaps(field, step, unit);
        Ok(())
    };

    #[inline(never)]
    fn prepare_tip_units[S: Simd, const C: usize, const STEP: usize](simd: S, kernels: splot_recon::KernelSelection, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, unit: usize, fill_holes: bool) -> crate::Result<()> => splot_core::in_scope!(simd, {
        let (width8, height8) = (field.width8, field.height8);
        if unit == 0 || !unit.is_multiple_of(STEP) || unit > 8 * C * STEP || 8 * C > MAX_TIP_UNIT8 || width8.checked_mul(height8) != Some(field.cells.len()) {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let (num, held, splat) = (references.ref_offset.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE), references.ref_offset & 0xffff, |v: i32| i32x8::splat(simd, v));
        let limit = splat(REFMVS_LIMIT);
        let get = { #[inline(always)] |words: &[i32], at: usize| words.get(at..).and_then(<[i32]>::first_chunk::<8>).map_or(splat(0), |l| i32x8::from_slice(simd, l)) };
        let put = { #[inline(always)] |words: &mut [i32], at: usize, v: i32x8<S>| if let Some(s) = words.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<8>) { v.store_array(s); } };
        let load = |plane: &[i32], at: usize| -> TipRow<S, C> { splot_core::simd::lanes_from_fn(#[inline(always)] |c| get(plane, at + 8 * c)) };
        let mut padded = [ProjectedTemporalMotionCell::default(); MAX_TIP_UNIT8];
        let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
        for by in (0..height8).step_by(unit) {
            let urows = (height8 - by).min(unit);
            for bx in (0..width8).step_by(unit) {
                let ucols = (width8 - bx).min(unit);
                let full = STEP == 1 && ucols == 8 * C;
                let (rows, cols, mut counts) = (urows.div_ceil(STEP), ucols.div_ceil(STEP), [splat(0); C]);
                for y in 0..rows {
                    let start = (by + y * STEP) * width8 + bx;
                    let mut cells = &field.cells[start..start + ucols];
                    if !full {
                        padded.fill(ProjectedTemporalMotionCell::default());
                        for (to, &from) in padded.iter_mut().zip(cells.iter().step_by(STEP)) { *to = from; }
                        cells = &padded;
                    }
                    let (words, at) = (cells.as_flattened(), (y + 1) * TIP_GRID + 1);
                    for (c, count) in counts.iter_mut().enumerate() {
                        let (mv, head) = get(words, 16 * c).deinterleave(get(words, 16 * c + 8));
                        let valid = head >> 16;
                        let den = ((head << 16) >> 16).max(splat(0)).min(splat(MAX_FRAME_DISTANCE));
                        let div = den.simd_eq(splat(0)).select(splat(0), (f32x8::splat(simd, 16_384.0) / den.to_float::<f32x8<S>>()).to_int::<i32x8<S>>());
                        let scale = {
                            #[inline(always)]
                            |mv: i32x8<S>| {
                                let s = mv * div;
                                let neg = (s * splat(num.signum())) >> 31;
                                let prod = (s >> 14) * splat(num) + (((s & splat(0x3fff)) * splat(num) + splat(1 << 13) + neg) >> 14);
                                prod.max(-limit).min(limit) & -valid
                            }
                        };
                        *count += valid;
                        for (p, v) in planes.iter_mut().zip([valid, scale((mv << 16) >> 16), scale(mv >> 16)]) { put(p, at + 8 * c, v); }
                    }
                }
                let below = (rows + 1) * TIP_GRID + 1;
                for p in &mut planes { p[below..below + 8 * C].fill(0); }
                let valid_count = counts.into_iter().fold(splat(0), |a, b| a + b).reduce_sum();
                if valid_count == 0 {
                    let empty = if fill_holes { [0; 2] } else { [0, held] };
                    for y in 0..urows {
                        let cells = &mut field.cells[(by + y) * width8 + bx..(by + y) * width8 + bx + ucols];
                        cells.fill(if STEP == 1 { empty } else { [0; 2] });
                        if STEP > 1 && !fill_holes && y.is_multiple_of(STEP) { cells.iter_mut().step_by(STEP).for_each(|c| *c = empty); }
                    }
                    continue;
                }
                if fill_holes && valid_count != (rows * cols) as i32 && !splot_recon::tip_v4::fill_tip_holes_v4(kernels, &mut planes, rows, cols) { fill_tip_holes(simd, &mut planes, rows, cols); }
                for y in 0..urows {
                    let start = (by + y) * width8 + bx;
                    let cells = &mut field.cells[start..start + ucols];
                    if !y.is_multiple_of(STEP) { cells.fill(ProjectedTemporalMotionCell::default()); continue; }
                    let at = (y / STEP + 1) * TIP_GRID + 1;
                    let [valid, mv_row, mv_col] = if fill_holes {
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
                    if STEP > 1 { cells.fill(ProjectedTemporalMotionCell::default()); }
                    let words = if full { cells.as_flattened_mut() } else { padded.as_flattened_mut() };
                    for c in 0..C {
                        let head = valid[c].simd_eq(splat(0)).select(splat(if fill_holes { 0 } else { held }), splat(held | PROJECTED_VALID));
                        let (low, high) = ((mv_row[c] & 0xffff) | (mv_col[c] << 16)).interleave(head);
                        put(words, 16 * c, low);
                        put(words, 16 * c + 8, high);
                    }
                    if !full { for (to, &from) in cells.iter_mut().step_by(STEP).zip(&padded) { *to = from; } }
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
    use super::super::{MotionVector, tests::projected_cell};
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
            let (cells, packed): (Vec<_>, Vec<_>) = (0..64)
                .map(|_| {
                    let valid = next(&mut state) % 4 != 0;
                    let offset = (next(&mut state) % 40) as i32 - 4;
                    let [row, col] = [(); 2].map(|()| i32::from(component(&mut state)));
                    let mv = MotionVector { row, col };
                    ((valid, mv, offset), projected_cell(valid, mv, offset))
                })
                .unzip();
            let mut field = ProjectedTemporalMotionField {
                width8: 8,
                height8: 8,
                cells: packed,
            };
            let prepared = crate::baseline_simd!(simd => prepare_tip_units::<_, 1, 1>(
                simd, splot_recon::KernelSelection::default(), &mut field, references, 8, false,
            ));
            assert!(prepared.is_ok(), "case {case}: {prepared:?}");
            for (i, (&got, &(valid, mv, offset))) in field.cells.iter().zip(&cells).enumerate() {
                let [row, col] = if valid {
                    let mv = super::super::project_tmvp_mv(mv, ref_offset, offset);
                    [mv.row, mv.col].map(|value| value.clamp(-REFMVS_LIMIT, REFMVS_LIMIT))
                } else {
                    [0, 0]
                };
                let want = projected_cell(valid, MotionVector { row, col }, ref_offset);
                assert_eq!(got, want, "case {case} cell {i} {mv:?} {offset}");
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
        let cells = (0..(width * height) as i16).map(|i| {
            let mv = [13, 19].map(|scale| (i * scale) % 512 - 256);
            (i % 5 != 0, 1 + i % 12, mv)
        });
        let digest = fingerprint(cells.clone().flat_map(|(valid, offset, mv)| {
            [u8::from(valid)]
                .into_iter()
                .chain(offset.to_le_bytes())
                .chain(mv.into_iter().flat_map(i16::to_le_bytes))
        }));
        let seed = ProjectedTemporalMotionField {
            width8: width,
            height8: height,
            cells: cells
                .map(|(valid, offset, mv)| {
                    let [row, col] = mv.map(i32::from);
                    let mv = super::MotionVector { row, col };
                    super::tests::projected_cell(valid, mv, offset.into())
                })
                .collect(),
        };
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
                                prepare_tip_field(
                                    backend,
                                    splot_recon::KernelSelection::of(resolved),
                                    f,
                                    references,
                                    step,
                                    unit,
                                    holes,
                                )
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
