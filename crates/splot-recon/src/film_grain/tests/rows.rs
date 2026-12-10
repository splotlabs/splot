// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{TestRng, round2, scale_lut};
use crate::ReconSample;
use crate::film_grain::{
    NoiseParams, SCALING_LUT_LEN, ScaleLut, add_luma_noise_row, add_noise_row,
};
use fearless_simd::Simd;

fn check_noise_rows<T: ReconSample + Eq + core::fmt::Debug>(simd: impl Simd, length: usize) {
    let depth = if T::MAX_VALUE == 255 { 8 } else { 10 };
    let max = (1 << depth) - 1;
    let params = NoiseParams {
        shift: 8,
        min: 0,
        max,
        extra_bits: depth - 8,
    };
    let mut rng = TestRng(0xfeed_face_cafe_babe);
    let src: Vec<_> = (0..length)
        .map(|i| {
            T::try_from_u16(match i % 5 {
                0 => 0,
                1 => max as u16,
                _ => (rng.next() as u16) & max as u16,
            })
            .unwrap()
        })
        .collect();
    let noise: Vec<_> = (0..length)
        .map(|_| (rng.next() as i16 & max as i16) - (1 << (depth - 1)))
        .collect();
    let coarse: [i32; SCALING_LUT_LEN] =
        std::array::from_fn(|i| (17 * i.min(255) as i32 + 31) % 256);
    let scales: Vec<_> = src
        .iter()
        .map(|x| scale_lut(&coarse, i32::from(x.to_u16()), depth) as i16)
        .collect();
    let mut expected = vec![T::try_from_u16(T::MAX_VALUE).unwrap(); length + 2];
    for i in 0..length {
        let value =
            i32::from(src[i].to_u16()) + round2(i32::from(scales[i]) * i32::from(noise[i]), 8);
        expected[i + 1] = T::try_from_u16(value.clamp(0, max) as u16).unwrap();
    }
    let mut output = vec![expected[0]; length + 2];
    add_noise_row(simd, &mut output[1..=length], &src, &scales, &noise, params).unwrap();
    assert_eq!(output, expected);
    output.fill(expected[0]);
    let lut = ScaleLut::new(&coarse, depth);
    add_luma_noise_row(simd, &mut output[1..=length], &src, &lut, &noise, params).unwrap();
    assert_eq!(output, expected);
}

#[test]
fn full_and_partial_noise_rows_match_the_scalar_oracle() {
    let (_, backend) = crate::kernel_backend::policy_and_backend();
    splot_core::with_simd!(backend.backend(), simd => {
        for length in [65, 1920] {
            check_noise_rows::<u8>(simd, length);
            check_noise_rows::<u16>(simd, length);
        }
    });
}
