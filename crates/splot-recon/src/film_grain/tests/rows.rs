// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::scale::{
    add_luma_noise_row, add_wide_scale_noise_row, luma_scale_row, scale_index_row,
};
use super::super::{
    ChromaMix, NoiseParams, SCALING_LUT_LEN, ScaleLut, ScaleTable, add_noise_row, chroma_index_row,
    init_scaling_lut, round2, scale_lut, scaling_points_for_plane,
};
use super::{TestRng, film_grain_model};
use crate::ReconError;
use splot_core::headers::film_grain::FilmGrainScalingPoint;

#[test]
fn row_kernels_match_scalar_oracle_across_lengths_and_tables() {
    let mut rng = TestRng(0xfeed_face_cafe_babe);
    let model = film_grain_model();
    let lengths = [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 97];
    let natural_pts = [(0, 86), (54, 90), (121, 108), (215, 73), (255, 64)]
        .map(|(v, s)| FilmGrainScalingPoint::new(v, s));
    let flat_pts = [
        FilmGrainScalingPoint::new(0, 99),
        FilmGrainScalingPoint::new(255, 99),
    ];
    let wide_pts = [
        FilmGrainScalingPoint::new(0, 300),
        FilmGrainScalingPoint::new(255, 700),
    ];

    splot_core::with_simd!(crate::test_backend(), simd => {
        for depth in [8u8, 10] {
            let max = (1i32 << depth) - 1;
            let params = NoiseParams { shift: 8, min: 0, max, extra_bits: depth - 8 };
            for pts in [scaling_points_for_plane(&model, 0), &natural_pts[..], &flat_pts[..], &wide_pts[..]] {
                let mut coarse = [0i32; SCALING_LUT_LEN];
                init_scaling_lut(pts, &mut coarse);
                let lut = ScaleLut::from_points(pts, depth);
                for &len in &lengths {
                    let src16: Vec<u16> = (0..len).map(|i| match i % 5 {
                        0 => 0, 1 => max as u16, _ => (rng.next() & max as u32) as u16,
                    }).collect();
                    let noise: Vec<i16> = (0..len).map(|_| (rng.next() & max as u32) as i16 - (1 << (depth - 1))).collect();
                    let idx: Vec<i16> = src16.iter().map(|&v| v as i16).collect();
                    let want_scale: Vec<i16> = idx.iter().map(|&v| scale_lut(&coarse, i32::from(v), depth) as i16).collect();
                    if !matches!(lut.table, ScaleTable::Wide { .. }) {
                        let mut got_sc = vec![0i16; len];
                        scale_index_row(simd, &mut got_sc, &idx, &lut);
                        assert_eq!(got_sc, want_scale);
                        let mut got_ls = vec![0i16; len];
                        luma_scale_row(simd, &mut got_ls, &src16, &lut);
                        assert_eq!(got_ls, want_scale);
                    }
                    let want_out: Vec<u16> = src16.iter().zip(&noise).map(|(&s, &n)| {
                        let sc = scale_lut(&coarse, i32::from(s), depth);
                        (i32::from(s) + round2(sc * i32::from(n), params.shift)).clamp(params.min, params.max) as u16
                    }).collect();
                    let mut got16 = vec![0u16; len];
                    match &lut.table {
                        ScaleTable::Wide { planes, tail } => {
                            add_wide_scale_noise_row(simd, &mut got16, &src16, Some(&idx), &noise, planes, *tail, depth, params).unwrap();
                        }
                        _ => {
                            add_luma_noise_row(simd, &mut got16, &src16, &lut, &noise, params).unwrap();
                        }
                    }
                    assert_eq!(got16, want_out, "u16 depth={depth} len={len}");
                    if depth == 8 {
                        let src8: Vec<u8> = src16.iter().map(|&v| v as u8).collect();
                        let mut got8 = vec![0u8; len];
                        match &lut.table {
                            ScaleTable::Wide { planes, tail } => {
                                add_wide_scale_noise_row(simd, &mut got8, &src8, None, &noise, planes, *tail, depth, params).unwrap();
                            }
                            _ => {
                                add_luma_noise_row(simd, &mut got8, &src8, &lut, &noise, params).unwrap();
                            }
                        }
                        assert!(got8.iter().map(|&v| u16::from(v)).eq(want_out.iter().copied()));
                        let mut add8 = vec![0u8; len];
                        let sc8: Vec<i16> = want_scale.iter().map(|&v| v.clamp(0, 255)).collect();
                        let want_add8: Vec<u8> = src8.iter().zip(&sc8).zip(&noise).map(|((&s, &sc), &n)| {
                            (i32::from(s) + round2(i32::from(sc) * i32::from(n), params.shift)).clamp(0, 255) as u8
                        }).collect();
                        add_noise_row::<_, _, false>(simd, &mut add8, &src8, &sc8, &noise, params).unwrap();
                        assert_eq!(add8, want_add8);
                    }
                }
            }
            let mix = ChromaMix { luma_mult: 23, mult: -19, offset: 7 << (depth - 8) };
            for &len in &lengths {
                for sub_x in [0usize, 1] {
                    let luma_len = len.checked_sub(1).map_or(0, |l| (l << sub_x) + 1);
                    let chroma: Vec<u16> = (0..len).map(|_| (rng.next() & max as u32) as u16).collect();
                    let luma: Vec<u16> = (0..luma_len).map(|_| (rng.next() & max as u32) as u16).collect();
                    let mut got = vec![0i16; len];
                    chroma_index_row(simd, &mut got, &chroma, &luma, sub_x, Some(mix), depth).unwrap();
                    let want: Vec<i16> = (0..len).map(|x| {
                        let lx = x << sub_x;
                        let avg = if sub_x == 1 {
                            round2(i32::from(luma[lx]) + i32::from(luma[(lx + 1).min(luma_len - 1)]), 1)
                        } else {
                            i32::from(luma[lx])
                        };
                        (((avg * i32::from(mix.luma_mult) + i32::from(chroma[x]) * i32::from(mix.mult)) >> 6) + mix.offset)
                            .clamp(0, max) as i16
                    }).collect();
                    assert_eq!(got, want, "chroma depth={depth} sub_x={sub_x} len={len}");
                }
            }
        }
        let mut short = [0u8; 4];
        let src_short = [0u8; 4];
        let bad = NoiseParams { shift: 8, min: 0, max: 300, extra_bits: 0 };
        assert!(matches!(add_noise_row::<_, _, false>(simd, &mut short, &src_short, &[1; 4], &[1; 4], bad), Err(ReconError::SampleValueUnsupportedStorage { .. })));
        let mut idx = [0i16; 4];
        assert!(matches!(chroma_index_row(simd, &mut idx, &[0u8; 4], &[0u8; 6], 1, None, 8), Err(ReconError::BufferLengthMismatch { .. })));
    });
}
