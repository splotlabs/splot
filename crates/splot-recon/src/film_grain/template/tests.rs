// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Level, Simd};
use splot_core::headers::film_grain::FilmGrainModel;
use splot_core::tables::conversion::GAUSSIAN_SEQUENCE;

use super::{GrainTemplates, generate_grain};
use crate::ReconError;
use crate::film_grain::tests::{TestRng, film_grain_model};
use crate::film_grain::{
    ActiveFilmGrain, GrainRng, LUMA_GRAIN_BASE, LUMA_GRAIN_HEIGHT, LUMA_GRAIN_WIDTH, round2,
};

fn ar_offsets(lag: u8, stride: usize) -> ([isize; 24], usize) {
    let (lag, mut out, mut n) = (i32::from(lag), [0; 24], 0);
    'outer: for dr in -lag..=0 {
        for dc in -lag..=lag {
            if dr == 0 && dc == 0 {
                break 'outer;
            }
            out[n] = dr as isize * stride as isize + dc as isize;
            n += 1;
        }
    }
    (out, n)
}

pub(in crate::film_grain) fn scalar_templates(
    grain: &ActiveFilmGrain<'_>,
    sub_x: usize,
    sub_y: usize,
    bd: u8,
    (gmin, gmax): (i32, i32),
) -> GrainTemplates {
    let (m, shift) = (grain.model, 12 - bd + grain.model.grain_scale_shift);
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
        m.num_y_points > 0,
    );
    let (yoff, yn) = ar_offsets(m.ar_coeff_lag, LUMA_GRAIN_WIDTH);
    let ar_shift = m.ar_coeff_shift_minus_6 + 6;
    for r in LUMA_GRAIN_BASE..LUMA_GRAIN_HEIGHT {
        for c in LUMA_GRAIN_BASE..(LUMA_GRAIN_WIDTH - LUMA_GRAIN_BASE) {
            let idx = r * LUMA_GRAIN_WIDTH + c;
            let s: i32 = yoff[..yn]
                .iter()
                .zip(&m.ar_coeffs_y)
                .map(|(&o, &k)| luma[(idx as isize + o) as usize] * k)
                .sum();
            luma[idx] = (luma[idx] + round2(s, ar_shift)).clamp(gmin, gmax);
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
        m.num_cb_points > 0 || m.chroma_scaling_from_luma,
    );
    let mut cr = fill(
        cw,
        ch,
        grain.grain_seed ^ 0x49d8,
        m.num_cr_points > 0 || m.chroma_scaling_from_luma,
    );
    let (coff, cn) = ar_offsets(m.ar_coeff_lag, cw);
    let (lcb, lcr) = (
        m.ar_coeffs_cb.get(cn).copied().unwrap_or(0),
        m.ar_coeffs_cr.get(cn).copied().unwrap_or(0),
    );
    for r in LUMA_GRAIN_BASE..ch {
        for c in LUMA_GRAIN_BASE..(cw - LUMA_GRAIN_BASE) {
            let idx = r * cw + c;
            let (mut scb, mut scr) = (0, 0);
            for (pos, &o) in coff[..cn].iter().enumerate() {
                let src = (idx as isize + o) as usize;
                scb += cb[src] * m.ar_coeffs_cb.get(pos).copied().unwrap_or(0);
                scr += cr[src] * m.ar_coeffs_cr.get(pos).copied().unwrap_or(0);
            }
            if m.num_y_points > 0 {
                let (lx, ly) = (
                    ((c - LUMA_GRAIN_BASE) << sub_x) + LUMA_GRAIN_BASE,
                    ((r - LUMA_GRAIN_BASE) << sub_y) + LUMA_GRAIN_BASE,
                );
                let mut avg = 0;
                for yo in 0..=sub_y {
                    for xo in 0..=sub_x {
                        avg += luma[(ly + yo) * LUMA_GRAIN_WIDTH + lx + xo];
                    }
                }
                let avg = round2(avg, (sub_x + sub_y) as u8);
                scb += avg * lcb;
                scr += avg * lcr;
            }
            cb[idx] = (cb[idx] + round2(scb, ar_shift)).clamp(gmin, gmax);
            cr[idx] = (cr[idx] + round2(scr, ar_shift)).clamp(gmin, gmax);
        }
    }
    let narrow = |v: Vec<i32>| v.into_iter().map(|s| s.clamp(gmin, gmax) as i16).collect();
    GrainTemplates {
        y: narrow(luma),
        cb: narrow(cb),
        cr: narrow(cr),
        chroma_width: cw,
    }
}

pub(in crate::film_grain) fn build_model(
    rng: &mut TestRng,
    lag: u8,
    pts: [bool; 3],
    from_luma: bool,
    fill: u8,
) -> FilmGrainModel {
    let mut m = film_grain_model();
    (m.ar_coeff_lag, m.chroma_scaling_from_luma) = (lag, from_luma);
    (m.num_y_points, m.num_cb_points, m.num_cr_points) =
        (pts[0].into(), pts[1].into(), pts[2].into());
    m.grain_scale_shift = (rng.next() % 4) as u8;
    let ytaps = 2 * usize::from(lag) * (usize::from(lag) + 1);
    let mut coeffs = |active: bool, count: usize| -> Vec<i32> {
        (0..if active { count } else { 0 })
            .map(|i| match fill {
                0 => (rng.next() % 256) as i32 - 128,
                1 => {
                    if i & 1 == 0 {
                        -128
                    } else {
                        127
                    }
                }
                2 => 127,
                _ => -128,
            })
            .collect()
    };
    let ctaps = ytaps + usize::from(pts[0]);
    m.ar_coeffs_y = coeffs(pts[0], ytaps);
    m.ar_coeffs_cb = coeffs(pts[1] || from_luma, ctaps);
    m.ar_coeffs_cr = coeffs(pts[2] || from_luma, ctaps);
    m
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
                    let mut m = build_model(&mut rng, lag, pts, from_luma, fill);
                    m.ar_coeff_shift_minus_6 = ar_shift;
                    let seed = match rng.next() % 4 {
                        0 => 0,
                        1 => u16::MAX,
                        _ => rng.next() as u16,
                    };
                    let grain = ActiveFilmGrain {
                        model: &m,
                        grain_seed: seed,
                    };
                    for (sx, sy) in [(1, 1), (1, 0), (0, 0)] {
                        for bd in [8, 10] {
                            let range = (-(1 << (bd - 1)), (1 << (bd - 1)) - 1);
                            let want = scalar_templates(&grain, sx, sy, bd, range);
                            let mut got = GrainTemplates::default();
                            generate_grain(simd, &grain, sx, sy, bd, range, &mut got).unwrap();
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
    for m in [
        {
            let mut x = valid();
            x.ar_coeff_lag = 4;
            x
        },
        {
            let mut x = valid();
            x.ar_coeffs_cb.pop();
            x
        },
        {
            let mut x = valid();
            x.ar_coeffs_cr[3] = 128;
            x
        },
    ] {
        let g = ActiveFilmGrain {
            model: &m,
            grain_seed: 0,
        };
        assert_eq!(
            baseline_simd!(simd => {
                let mut got = GrainTemplates::default();
                generate_grain(simd, &g, 1, 1, 8, (-128, 127), &mut got)
            })
            .err(),
            Some(ReconError::InvalidParameter {
                context: "FilmGrainModelOutOfRange"
            })
        );
    }
}
