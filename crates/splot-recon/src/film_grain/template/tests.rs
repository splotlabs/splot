// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Level, Simd};
use splot_core::tables::conversion::GAUSSIAN_SEQUENCE;

use super::{GrainTemplates, generate_grain};
use crate::ReconError;
use crate::film_grain::tests::{TestRng, build_model};
use crate::film_grain::{
    ActiveFilmGrain, GrainRng, LUMA_GRAIN_BASE, LUMA_GRAIN_HEIGHT, LUMA_GRAIN_WIDTH, round2,
};

fn ar_offsets(lag: u8, stride: usize) -> Vec<isize> {
    let lag = i32::from(lag);
    (-lag..=0)
        .flat_map(|dr| (-lag..=lag).map(move |dc| (dr, dc)))
        .take_while(|&(dr, dc)| dr != 0 || dc != 0)
        .map(|(dr, dc)| dr as isize * stride as isize + dc as isize)
        .collect()
}

pub(in crate::film_grain) fn scalar_templates(
    grain: &ActiveFilmGrain<'_>,
    sub_x: usize,
    sub_y: usize,
    depth: u8,
    (gmin, gmax): (i32, i32),
) -> GrainTemplates {
    let (model, shift, ar_shift) = (
        grain.model,
        12 - depth + grain.model.grain_scale_shift,
        grain.model.ar_coeff_shift_minus_6 + 6,
    );
    let fill = |w: usize, h: usize, seed: u16, active: bool| -> Vec<i32> {
        let mut rng = GrainRng::new(seed);
        (0..w * h)
            .map(|_| {
                round2(
                    if active {
                        GAUSSIAN_SEQUENCE[rng.get(11)]
                    } else {
                        0
                    },
                    shift,
                )
            })
            .collect()
    };
    let mut luma = fill(
        LUMA_GRAIN_WIDTH,
        LUMA_GRAIN_HEIGHT,
        grain.grain_seed,
        model.num_y_points > 0,
    );
    let y_off = ar_offsets(model.ar_coeff_lag, LUMA_GRAIN_WIDTH);
    for row in LUMA_GRAIN_BASE..LUMA_GRAIN_HEIGHT {
        for col in LUMA_GRAIN_BASE..(LUMA_GRAIN_WIDTH - LUMA_GRAIN_BASE) {
            let idx = row * LUMA_GRAIN_WIDTH + col;
            let sum: i32 = y_off
                .iter()
                .zip(&model.ar_coeffs_y)
                .map(|(&off, &c)| luma[(idx as isize + off) as usize] * c)
                .sum();
            luma[idx] = (luma[idx] + round2(sum, ar_shift)).clamp(gmin, gmax);
        }
    }
    let (cw, ch) = (
        if sub_x == 1 { 44 } else { 82 },
        if sub_y == 1 { 38 } else { 73 },
    );
    let mut cb = fill(
        cw,
        ch,
        grain.grain_seed ^ 0xb524,
        model.num_cb_points > 0 || model.chroma_scaling_from_luma,
    );
    let mut cr = fill(
        cw,
        ch,
        grain.grain_seed ^ 0x49d8,
        model.num_cr_points > 0 || model.chroma_scaling_from_luma,
    );
    let c_off = ar_offsets(model.ar_coeff_lag, cw);
    let (lcb, lcr) = (
        model.ar_coeffs_cb.get(c_off.len()).copied().unwrap_or(0),
        model.ar_coeffs_cr.get(c_off.len()).copied().unwrap_or(0),
    );
    for row in LUMA_GRAIN_BASE..ch {
        for col in LUMA_GRAIN_BASE..(cw - LUMA_GRAIN_BASE) {
            let idx = row * cw + col;
            let (mut sum_cb, mut sum_cr) =
                c_off
                    .iter()
                    .enumerate()
                    .fold((0, 0), |(sb, sr), (pos, &off)| {
                        let src = (idx as isize + off) as usize;
                        (
                            sb + cb[src] * model.ar_coeffs_cb.get(pos).copied().unwrap_or(0),
                            sr + cr[src] * model.ar_coeffs_cr.get(pos).copied().unwrap_or(0),
                        )
                    });
            if model.num_y_points > 0 {
                let (lx, ly) = (
                    ((col - LUMA_GRAIN_BASE) << sub_x) + LUMA_GRAIN_BASE,
                    ((row - LUMA_GRAIN_BASE) << sub_y) + LUMA_GRAIN_BASE,
                );
                let avg: i32 = (0..=sub_y)
                    .flat_map(|yo| (0..=sub_x).map(move |xo| (xo, yo)))
                    .map(|(xo, yo)| luma[(ly + yo) * LUMA_GRAIN_WIDTH + lx + xo])
                    .sum();
                let avg = round2(avg, (sub_x + sub_y) as u8);
                sum_cb += avg * lcb;
                sum_cr += avg * lcr;
            }
            cb[idx] = (cb[idx] + round2(sum_cb, ar_shift)).clamp(gmin, gmax);
            cr[idx] = (cr[idx] + round2(sum_cr, ar_shift)).clamp(gmin, gmax);
        }
    }
    let narrow = |vals: Vec<i32>| {
        vals.into_iter()
            .map(|s| s.clamp(gmin, gmax) as i16)
            .collect()
    };
    GrainTemplates {
        y: narrow(luma),
        cb: narrow(cb),
        cr: narrow(cr),
        chroma_width: cw,
    }
}

fn templates_match_scalar<S: Simd>(simd: S) {
    let mut rng = TestRng(0x7a31_c0de_91f4_2b6d);
    let planes = [
        ([true, true, true], false),
        ([true, false, false], true),
        ([false, true, true], false),
        ([true, true, false], false),
        ([true, false, true], false),
        ([false, false, false], true),
    ];
    for lag in 0..=3 {
        for ar_shift in [0, 3] {
            for fill in 0..4u8 {
                for (pts, from_luma) in planes {
                    let mut model = build_model(&mut rng, lag, pts, from_luma, fill);
                    model.ar_coeff_shift_minus_6 = ar_shift;
                    let seed = match rng.next() % 4 {
                        0 => 0,
                        1 => u16::MAX,
                        _ => rng.next() as u16,
                    };
                    let grain = ActiveFilmGrain {
                        model: &model,
                        grain_seed: seed,
                    };
                    for (sub_x, sub_y) in [(1, 1), (1, 0), (0, 0)] {
                        for depth in [8, 10] {
                            let range = (-(1 << (depth - 1)), (1 << (depth - 1)) - 1);
                            let want = scalar_templates(&grain, sub_x, sub_y, depth, range);
                            let mut got = GrainTemplates::default();
                            generate_grain(simd, &grain, sub_x, sub_y, depth, range, &mut got)
                                .unwrap();
                            assert_eq!(
                                (got.chroma_width, got.y, got.cb, got.cr),
                                (want.chroma_width, want.y, want.cb, want.cr)
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn templates_match_the_scalar_process() {
    fearless_simd::dispatch!(Level::new(), simd => templates_match_scalar(simd));
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = Level::new().as_sse4_2() {
        templates_match_scalar(simd);
    }
    let valid = || build_model(&mut TestRng(2), 2, [true; 3], false, 0);
    for model in [
        {
            let mut bad = valid();
            bad.ar_coeff_lag = 4;
            bad
        },
        {
            let mut bad = valid();
            bad.ar_coeffs_cb.pop();
            bad
        },
        {
            let mut bad = valid();
            bad.ar_coeffs_cr[3] = 128;
            bad
        },
    ] {
        assert_eq!(
            baseline_simd!(simd => generate_grain(simd, &ActiveFilmGrain { model: &model, grain_seed: 0 }, 1, 1, 8, (-128, 127), &mut GrainTemplates::default())).err(),
            Some(ReconError::InvalidParameter { context: "FilmGrainModelOutOfRange" })
        );
    }
}
