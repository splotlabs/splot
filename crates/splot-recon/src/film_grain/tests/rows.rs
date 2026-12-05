// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The chroma index and noise row kernels against the AV2 § 7.21.7.5 sample
//! rule (`docs/spec/av2/1.0.0/07-decoding-process.md#s-7-21-7`) at every row
//! length: each remainder of a vector group, rows shorter
//! than one group and odd luma widths under horizontal subsampling. Slots past
//! the row must keep their guard value.

use fearless_simd::{Level, Simd};

use super::TestRng;
use crate::ReconError;
use splot_core::headers::film_grain::FilmGrainScalingPoint;

use crate::film_grain::scale::{
    add_luma_noise_row, add_luma_noise_u8, add_luma_noise_u16, add_wide_scale_noise_row,
    luma_scale_row, scale_index_row,
};
use crate::film_grain::{
    ChromaMix, NoiseParams, ScaleLut, ScaleTable, add_noise_row, chroma_index_row,
    init_scaling_lut, round2, scale_lut,
};

const GUARD: i16 = 0x5a5a;

/// Runs `$check` on the best host level and on the 128-bit x86 level.
macro_rules! on_each_level {
    ($check:ident) => {
        fearless_simd::dispatch!(Level::new(), simd => $check(simd));
        #[cfg(target_arch = "x86_64")]
        if let Some(simd) = Level::new().as_sse4_2() {
            $check(simd);
        }
    };
}

/// A sample of `depth` bits: random, or either end of the range.
fn sample(rng: &mut TestRng, depth: u8, extreme: bool) -> u16 {
    let max = (1_u32 << depth) - 1;
    let value = rng.next();
    if extreme {
        if value & 1 == 0 { 0 } else { max as u16 }
    } else {
        (value & max) as u16
    }
}

/// § 7.21.7.5 `merged` of chroma column `col`, written out sample by sample.
fn merged(
    chroma: &[u16],
    luma: &[u16],
    col: usize,
    sub_x: usize,
    mix: Option<ChromaMix>,
    depth: u8,
) -> i16 {
    let luma_x = col << sub_x;
    let average = if sub_x == 1 {
        let next = (luma_x + 1).min(luma.len() - 1);
        (i32::from(luma[luma_x]) + i32::from(luma[next]) + 1) >> 1
    } else {
        i32::from(luma[luma_x])
    };
    let index = mix.map_or(average, |mix| {
        let combined =
            average * i32::from(mix.luma_mult) + i32::from(chroma[col]) * i32::from(mix.mult);
        ((combined >> 6) + mix.offset).clamp(0, (1 << depth) - 1)
    });
    index as i16
}

fn chroma_index_matches<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2221_c4a0_17de_9b35);
    for depth in [8, 10] {
        let offset_bits = depth - 8;
        let mut mixes = vec![
            None,
            Some(ChromaMix {
                luma_mult: -128,
                mult: 127,
                offset: 255 << offset_bits,
            }),
            Some(ChromaMix {
                luma_mult: 127,
                mult: -128,
                offset: -256 << offset_bits,
            }),
        ];
        for sub_x in [0, 1] {
            for len in 1..=50 {
                let luma_widths = if sub_x == 1 {
                    vec![2 * len - 1, 2 * len]
                } else {
                    vec![len]
                };
                for luma_width in luma_widths {
                    for extreme in [false, true] {
                        mixes.push(Some(ChromaMix {
                            luma_mult: (rng.next() % 256) as i16 - 128,
                            mult: (rng.next() % 256) as i16 - 128,
                            offset: ((rng.next() % 512) as i32 - 256) << offset_bits,
                        }));
                        let chroma: Vec<u16> =
                            (0..len).map(|_| sample(&mut rng, depth, extreme)).collect();
                        let luma: Vec<u16> = (0..luma_width)
                            .map(|_| sample(&mut rng, depth, extreme))
                            .collect();
                        for &mix in &mixes {
                            let expected: Vec<i16> = (0..len)
                                .map(|col| merged(&chroma, &luma, col, sub_x, mix, depth))
                                .collect();
                            let mut index = vec![GUARD; len + 16];
                            if depth == 8 {
                                let narrow = |values: &[u16]| -> Vec<u8> {
                                    values.iter().map(|&value| value as u8).collect()
                                };
                                let (chroma, luma) = (narrow(&chroma), narrow(&luma));
                                chroma_index_row(
                                    simd, &mut index, &chroma, &luma, sub_x, mix, depth,
                                )
                                .unwrap();
                            } else {
                                chroma_index_row(
                                    simd, &mut index, &chroma, &luma, sub_x, mix, depth,
                                )
                                .unwrap();
                            }
                            let context = format!(
                                "{depth}-bit, sub_x {sub_x}, {len} columns, luma {luma_width}, \
                                 extreme {extreme}, mix {}",
                                mix.is_some()
                            );
                            assert_eq!(index[..len], expected, "{context}");
                            assert!(index[len..].iter().all(|&slot| slot == GUARD), "{context}");
                        }
                        mixes.pop();
                    }
                }
            }
        }
    }
}

#[test]
fn chroma_index_matches_the_scalar_merge_at_every_row_length() {
    on_each_level!(chroma_index_matches);
}

fn noise_rows_match<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2221_0e15_e7a1_c0b3);
    for depth in [8, 10] {
        let limit = 1_i16 << (depth - 1);
        for len in 1..=100 {
            for extreme in [false, true] {
                let shift = 8 + (rng.next() % 4) as u8;
                let restricted = rng.next() & 1 == 0;
                let params = NoiseParams {
                    shift,
                    min: if restricted { 16 << (depth - 8) } else { 0 },
                    max: if restricted {
                        235 << (depth - 8)
                    } else {
                        (1 << depth) - 1
                    },
                    extra_bits: depth - 8,
                };
                let samples: Vec<u16> = (0..len + 32)
                    .map(|_| sample(&mut rng, depth, extreme))
                    .collect();
                let scale: Vec<i16> = (0..len)
                    .map(|_| {
                        if extreme {
                            255
                        } else {
                            (rng.next() % 256) as i16
                        }
                    })
                    .collect();
                let noise: Vec<i16> = (0..len)
                    .map(|lane| match (extreme, lane % 2) {
                        (true, 0) => -limit,
                        (true, _) => limit - 1,
                        _ => (rng.next() % (2 * limit) as u32) as i16 - limit,
                    })
                    .collect();
                let mut expected = samples.clone(); // splot-copy-ok: the oracle's own row
                for ((sample, &scale), &noise) in expected.iter_mut().zip(&scale).zip(&noise) {
                    let delta = round2(i32::from(scale) * i32::from(noise), shift);
                    *sample = (i32::from(*sample) + delta).clamp(params.min, params.max) as u16;
                }
                let context =
                    format!("{depth}-bit, {len} samples, shift {shift}, extreme {extreme}");
                for wide in [false, true] {
                    if depth == 8 {
                        let mut row: Vec<u8> = samples.iter().map(|&value| value as u8).collect();
                        let result = if wide {
                            add_noise_row::<_, _, true>(simd, &mut row, &scale, &noise, params)
                        } else {
                            add_noise_row::<_, _, false>(simd, &mut row, &scale, &noise, params)
                        };
                        result.unwrap();
                        assert!(
                            row.iter()
                                .copied()
                                .map(u16::from)
                                .eq(expected.iter().copied()),
                            "{context}, wide {wide}"
                        );
                    } else {
                        let mut row = samples.clone(); // splot-copy-ok: the kernel's own row
                        let result = if wide {
                            add_noise_row::<_, _, true>(simd, &mut row, &scale, &noise, params)
                        } else {
                            add_noise_row::<_, _, false>(simd, &mut row, &scale, &noise, params)
                        };
                        result.unwrap();
                        assert_eq!(row, expected, "{context}, wide {wide}");
                    }
                }
            }
        }
    }
}

/// The 32 samples past each row are its guard: the scale and noise rows end
/// at the row's length.
#[test]
fn noise_rows_match_the_scalar_rule_at_every_row_length() {
    on_each_level!(noise_rows_match);
}

#[test]
fn noise_beyond_the_sample_storage_is_an_error() {
    let params = NoiseParams {
        shift: 8,
        min: 0,
        max: 1023,
        extra_bits: 2,
    };
    let mut row = [0_u8; 4];
    let result = baseline_simd!(simd => add_noise_row::<_, _, false>(simd, &mut row, &[0; 4], &[0; 4], params));
    assert_eq!(
        result,
        Err(ReconError::SampleValueUnsupportedStorage {
            sample_type: "u8",
            value: 1023,
            max: 255,
        })
    );
    assert_eq!(row, [0; 4]);
}

#[test]
fn luma_short_of_the_last_chroma_column_is_an_error() {
    let mut index = [GUARD; 4];
    let result = baseline_simd!(simd => chroma_index_row(simd, &mut index, &[0_u8; 4], &[0_u8; 6], 1, None, 8));
    assert_eq!(
        result,
        Err(ReconError::BufferLengthMismatch {
            expected: 7,
            actual: 6,
        })
    );
    assert_eq!(index, [GUARD; 4]);
}

fn scale_lookups_match<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2239_5ca1_e100_0001);
    let table: [u8; 256] = core::array::from_fn(|i| match i % 8 {
        0 => 0,
        1 => 255,
        _ => rng.next() as u8,
    });
    let coarse = core::array::from_fn(|i| i32::from(table[i.min(255)]));
    for depth in [8_u8, 10] {
        let lut_raw = ScaleLut::new(&coarse, depth);
        for len in 0..=140 {
            let mut u16_samples: Vec<u16> = (0..len)
                .map(|i| match i % 16 {
                    0 => 0,
                    1 => 255,
                    2 => 1020,
                    3 => 1023,
                    4 => 4095,
                    5 => u16::MAX,
                    _ => (rng.next() & ((1 << depth) - 1)) as u16,
                })
                .collect();
            if depth == 8 {
                let u8_samples: Vec<u8> = u16_samples.iter().map(|&v| v as u8).collect();
                let expected: Vec<i16> = u8_samples
                    .iter()
                    .map(|&v| scale_lut(&coarse, i32::from(v), 8) as i16)
                    .collect();
                let mut actual = vec![GUARD; len + 64];
                luma_scale_row(simd, &mut actual[..len], &u8_samples, &lut_raw);
                assert_eq!(actual[..len], expected, "luma_scale u8 len={len}");
                assert!(actual[len..].iter().all(|&s| s == GUARD));
            }
            let expected_u16: Vec<i16> = u16_samples
                .iter()
                .map(|&v| scale_lut(&coarse, i32::from(v), depth) as i16)
                .collect();
            let mut actual_u16 = vec![GUARD; len + 64];
            luma_scale_row(simd, &mut actual_u16[..len], &u16_samples, &lut_raw);
            assert_eq!(
                actual_u16[..len],
                expected_u16,
                "luma_scale u16 d={depth} len={len}"
            );
            assert!(actual_u16[len..].iter().all(|&s| s == GUARD));

            let i16_indices: Vec<i16> = u16_samples
                .iter_mut()
                .enumerate()
                .map(|(i, &mut v)| if i % 17 == 0 { -5 } else { (v & 0x7fff) as i16 })
                .collect();
            let expected_idx: Vec<i16> = i16_indices
                .iter()
                .map(|&v| scale_lut(&coarse, i32::from(v.max(0)), depth) as i16)
                .collect();
            let mut actual_idx = vec![GUARD; len + 64];
            scale_index_row(simd, &mut actual_idx[..len], &i16_indices, &lut_raw);
            assert_eq!(
                actual_idx[..len],
                expected_idx,
                "scale_index d={depth} len={len}"
            );
            assert!(actual_idx[len..].iter().all(|&s| s == GUARD));
        }
    }
}

fn point_sets_match<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2239_5e6a_e100_0004);
    let pt = FilmGrainScalingPoint::new;
    let point_sets: Vec<Vec<FilmGrainScalingPoint>> = vec![
        vec![],
        vec![pt(42, 117)],
        vec![pt(0, 64), pt(121, 108), pt(255, 64)],
        vec![pt(0, 20), pt(255, 140)],
        vec![pt(0, 0), pt(255, 255)],
        vec![pt(10, 200), pt(11, 5), pt(250, 255)],
        (0..14).map(|i| pt(i * 19 + 3, rng.next() % 256)).collect(),
        (0..14)
            .map(|i| pt(i * 18, if i % 2 == 0 { 0 } else { 255 }))
            .collect(),
    ];
    for (set_id, points) in point_sets.iter().enumerate() {
        let mut coarse = [0_i32; 257];
        init_scaling_lut(points, &mut coarse);
        for depth in [8_u8, 10] {
            let lut = ScaleLut::from_points(points, depth);
            assert_eq!(matches!(lut.table, ScaleTable::Flat(_)), set_id <= 1);
            if depth > 8 && (set_id == 2 || set_id == 3) {
                assert!(
                    matches!(
                        lut.table,
                        ScaleTable::Bytes {
                            packed: Some(_),
                            ..
                        }
                    ),
                    "set {set_id} should pack into 8 bits"
                );
            }
            if depth > 8 && (set_id == 4 || set_id == 5) {
                assert!(
                    matches!(lut.table, ScaleTable::Bytes { packed: None, .. }),
                    "set {set_id} exceeds 8-bit packing"
                );
            }
            let limit = 1_i16 << (depth - 1);
            for len in [0, 1, 15, 16, 23, 31, 32, 33, 63, 64, 65, 100] {
                let samples: Vec<u16> = (0..len + 32)
                    .map(|i| match i % 13 {
                        0 => 0,
                        1 => 255,
                        2 => 1020,
                        3 => 1023,
                        4 => 4095,
                        _ => (rng.next() & ((1 << depth) - 1)) as u16,
                    })
                    .collect();
                let expected_scale: Vec<i16> = samples[..len]
                    .iter()
                    .map(|&v| scale_lut(&coarse, i32::from(v), depth) as i16)
                    .collect();
                let mut actual_scale = vec![GUARD; len + 32];
                luma_scale_row(simd, &mut actual_scale[..len], &samples[..len], &lut);
                assert_eq!(
                    actual_scale[..len],
                    expected_scale,
                    "point_set scale u16 set={set_id} d={depth} len={len}"
                );
                assert!(actual_scale[len..].iter().all(|&s| s == GUARD));

                let idx: Vec<i16> = samples[..len]
                    .iter()
                    .map(|&v| (v & 0x7fff) as i16)
                    .collect();
                let mut actual_idx = vec![GUARD; len + 32];
                scale_index_row(simd, &mut actual_idx[..len], &idx, &lut);
                assert_eq!(actual_idx[..len], expected_scale);

                let noise: Vec<i16> = (0..len)
                    .map(|_| (rng.next() % (2 * limit) as u32) as i16 - limit)
                    .collect();
                let params = NoiseParams {
                    shift: 8 + (set_id as u8 % 4),
                    min: 16 << (depth - 8),
                    max: 235 << (depth - 8),
                    extra_bits: depth - 8,
                };
                let mut expected = samples.clone(); // splot-copy-ok: oracle row
                for (sample, &grain) in expected[..len].iter_mut().zip(&noise) {
                    let s = scale_lut(&coarse, i32::from(*sample), depth);
                    let delta = round2(s * i32::from(grain), params.shift);
                    *sample = (i32::from(*sample) + delta).clamp(params.min, params.max) as u16;
                }
                let mut actual16 = samples.clone(); // splot-copy-ok: kernel row
                add_luma_noise_row(simd, &mut actual16, &lut, &noise, params).unwrap();
                assert_eq!(
                    actual16, expected,
                    "point_set fused u16 set={set_id} d={depth} len={len}"
                );
                if depth == 8 {
                    let mut actual8: Vec<u8> = samples.iter().map(|&v| v as u8).collect();
                    let mut expected8: Vec<u8> = samples.iter().map(|&v| v as u8).collect();
                    for (sample, &grain) in expected8[..len].iter_mut().zip(&noise) {
                        let s = scale_lut(&coarse, i32::from(*sample), 8);
                        let delta = round2(s * i32::from(grain), params.shift);
                        *sample = (i32::from(*sample) + delta).clamp(params.min, params.max) as u8;
                    }
                    add_luma_noise_row(simd, &mut actual8, &lut, &noise, params).unwrap();
                    assert_eq!(
                        actual8, expected8,
                        "point_set fused u8 set={set_id} len={len}"
                    );
                }
            }
        }
    }
}

#[test]
fn point_sets_match_scalar_oracle_at_every_row_length() {
    on_each_level!(point_sets_match);
}

#[test]
fn scale_lookups_match_scalar_oracle_at_every_row_length() {
    on_each_level!(scale_lookups_match);
}

fn fused_luma_matches<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2239_f05e_d100_0002);
    let table: [u8; 256] = core::array::from_fn(|i| match i % 7 {
        0 => 0,
        1 => 255,
        _ => rng.next() as u8,
    });
    let coarse = core::array::from_fn(|i| i32::from(table[i.min(255)]));
    for depth in [8_u8, 10] {
        let limit = 1_i16 << (depth - 1);
        for len in 0..=140 {
            let shift = 8 + (len as u8 % 4);
            let params = NoiseParams {
                shift,
                min: 16 << (depth - 8),
                max: 235 << (depth - 8),
                extra_bits: depth - 8,
            };
            let samples: Vec<u16> = (0..len + 64)
                .map(|i| match i % 11 {
                    0 => 0,
                    1 => (1_u16 << depth) - 1,
                    _ => (rng.next() & ((1 << depth) - 1)) as u16,
                })
                .collect();
            let noise: Vec<i16> = (0..len)
                .map(|i| match i % 5 {
                    0 => -limit,
                    1 => limit - 1,
                    _ => (rng.next() % (2 * limit) as u32) as i16 - limit,
                })
                .collect();
            let mut expected = samples.clone(); // splot-copy-ok: oracle row
            for (sample, &grain) in expected[..len].iter_mut().zip(&noise) {
                let s = scale_lut(&coarse, i32::from(*sample), depth);
                let delta = round2(s * i32::from(grain), shift);
                *sample = (i32::from(*sample) + delta).clamp(params.min, params.max) as u16;
            }
            for wide in [false, true] {
                if depth == 8 {
                    let mut row: Vec<u8> = samples.iter().map(|&v| v as u8).collect();
                    let res = if wide {
                        add_luma_noise_u8::<_, true>(simd, &mut row, &table, &noise, params)
                    } else {
                        add_luma_noise_u8::<_, false>(simd, &mut row, &table, &noise, params)
                    };
                    res.unwrap();
                    assert!(
                        row.iter()
                            .copied()
                            .map(u16::from)
                            .eq(expected.iter().copied()),
                        "fused u8 len={len} wide={wide}"
                    );
                }
                let mut row16 = samples.clone(); // splot-copy-ok: kernel row
                let res = if wide {
                    add_luma_noise_u16::<_, true>(simd, &mut row16, &table, &noise, params)
                } else {
                    add_luma_noise_u16::<_, false>(simd, &mut row16, &table, &noise, params)
                };
                res.unwrap();
                assert_eq!(row16, expected, "fused u16 d={depth} len={len} wide={wide}");
            }
        }
    }
}

#[test]
fn fused_luma_matches_scalar_oracle_at_every_row_length() {
    on_each_level!(fused_luma_matches);
}

fn wide_scale_matches<S: Simd>(simd: S) {
    let mut rng = TestRng(0x2239_0000_32b1_7003);
    let mut coarse = [0_i32; 257];
    for (i, slot) in coarse[..256].iter_mut().enumerate() {
        *slot = match i % 5 {
            0 => 500 + i as i32 * 3,
            1 => -300 - i as i32,
            _ => (rng.next() % 1024) as i32 - 200,
        };
    }
    coarse[256] = coarse[255] + 73;
    for depth in [8_u8, 10, 12] {
        let lut = ScaleLut::new(&coarse, depth);
        let ScaleTable::Wide { planes, tail } = &lut.table else {
            panic!("expected wide scale table for depth {depth}");
        };
        let limit = 1_i16 << (depth - 1);
        for len in 0..=140 {
            let shift = 8 + (len as u8 % 4);
            let params = NoiseParams {
                shift,
                min: 0,
                max: (1 << depth) - 1,
                extra_bits: depth - 8,
            };
            let samples: Vec<u16> = (0..len + 64)
                .map(|_| (rng.next() & ((1 << depth) - 1)) as u16)
                .collect();
            let indices: Vec<i16> = (0..len)
                .map(|_| (rng.next() & ((1 << depth) - 1)) as i16)
                .collect();
            let noise: Vec<i16> = (0..len)
                .map(|_| (rng.next() % (2 * limit) as u32) as i16 - limit)
                .collect();
            for with_index in [false, true] {
                let mut expected = samples.clone(); // splot-copy-ok: oracle row
                for col in 0..len {
                    let idx = if with_index {
                        i32::from(indices[col])
                    } else {
                        i32::from(expected[col])
                    };
                    let s = scale_lut(&coarse, idx, depth);
                    let delta = round2(s.wrapping_mul(i32::from(noise[col])), shift);
                    expected[col] =
                        (i32::from(expected[col]) + delta).clamp(params.min, params.max) as u16;
                }
                let idx_opt = with_index.then_some(indices.as_slice());
                let mut actual = samples.clone(); // splot-copy-ok: kernel row
                add_wide_scale_noise_row(
                    simd,
                    &mut actual,
                    idx_opt,
                    &noise,
                    planes,
                    *tail,
                    lut.bit_depth,
                    params,
                )
                .unwrap();
                assert_eq!(
                    actual, expected,
                    "wide_scale u16 d={depth} len={len} idx={with_index}"
                );
                if depth == 8 {
                    let mut actual8: Vec<u8> = samples.iter().map(|&v| v as u8).collect();
                    add_wide_scale_noise_row(
                        simd,
                        &mut actual8,
                        idx_opt,
                        &noise,
                        planes,
                        *tail,
                        lut.bit_depth,
                        params,
                    )
                    .unwrap();
                    assert!(
                        actual8
                            .iter()
                            .copied()
                            .map(u16::from)
                            .eq(expected.iter().copied()),
                        "wide_scale u8 len={len} idx={with_index}"
                    );
                }
            }
        }
    }
}

#[test]
fn wide_scale_matches_scalar_oracle_at_every_row_length() {
    on_each_level!(wide_scale_matches);
}
