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
use crate::film_grain::{ChromaMix, NoiseParams, add_noise_row, chroma_index_row, round2};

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
