// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{TestRng, round2, scale_lut};
use crate::ReconSample;
use crate::film_grain::{
    NoiseParams, SCALING_LUT_LEN, add_luma_noise_u8, add_luma_noise_u16, add_noise_row,
};
use crate::wide_kernels::{
    GrainFn, LumaGrainFn,
    catalog::{RegisteredFixture, Row},
};
use std::hint::black_box;

struct GrainRow<T> {
    src: [T; 65],
    noise: [i16; 65],
    scales: [i16; 65],
    table: [u8; 256],
    params: NoiseParams,
    expected: [T; 67],
}

impl<T: ReconSample + Eq + core::fmt::Debug> GrainRow<T> {
    fn new() -> Self {
        let depth = if T::MAX_VALUE == 255 { 8 } else { 10 };
        let max = (1 << depth) - 1;
        let params = NoiseParams {
            shift: 8,
            min: 0,
            max,
            extra_bits: depth - 8,
        };
        let mut rng = TestRng(0xfeed_face_cafe_babe);
        let src = std::array::from_fn(|i| {
            T::try_from_u16(match i % 5 {
                0 => 0,
                1 => max as u16,
                _ => (rng.next() as u16) & max as u16,
            })
            .unwrap()
        });
        let noise = std::array::from_fn(|_| (rng.next() as i16 & max as i16) - (1 << (depth - 1)));
        let table = std::array::from_fn(|i| (17 * i + 31) as u8);
        let coarse: [i32; SCALING_LUT_LEN] = std::array::from_fn(|i| i32::from(table[i.min(255)]));
        let scales = src.map(|x| scale_lut(&coarse, i32::from(x.to_u16()), depth) as i16);
        let mut expected = [T::try_from_u16(T::MAX_VALUE).unwrap(); 67];
        for i in 0..65 {
            let value =
                i32::from(src[i].to_u16()) + round2(i32::from(scales[i]) * i32::from(noise[i]), 8);
            expected[i + 1] = T::try_from_u16(value.clamp(0, max) as u16).unwrap();
        }
        Self {
            src,
            noise,
            scales,
            table,
            params,
            expected,
        }
    }

    fn compare<Scale: ?Sized>(
        &self,
        row: &Row,
        scale: &Scale,
        scale_bytes: impl Iterator<Item = u8>,
        generic: impl Fn(&mut [T], &[T], &Scale, &[i16], NoiseParams) -> crate::Result<()>,
        wide: Option<FilmGrainCall<T, Scale>>,
    ) {
        let input = crate::kernel_timing::fingerprint(
            self.src
                .iter()
                .flat_map(|x| x.to_u16().to_le_bytes())
                .chain(self.noise.iter().flat_map(|x| x.to_le_bytes()))
                .chain(scale_bytes),
        );
        let layout = format!(
            r#""sample_type":"{}","bit_depth":{},"shape":[65],"shift":8,"clip":[0,{}],"destination_offset":1,"destination_length":67,"guard":{},"samples_per_call":65"#,
            T::TYPE_NAME,
            self.params.extra_bits + 8,
            self.params.max,
            T::MAX_VALUE
        );
        let inputs = (&self.src[..], scale, &self.noise[..], self.params);
        row.compare(
            ("65", &layout),
            input,
            [self.expected[0]; 67],
            |output| {
                let (src, scale, noise, params) = black_box(inputs);
                generic(&mut output[1..66], src, scale, noise, params)
            },
            wide.map(|call| {
                move |output: &mut [T; 67]| {
                    let (src, scale, noise, params) = black_box(inputs);
                    call(&mut output[1..66], src, scale, noise, params)
                }
            }),
            |output, result| {
                result.unwrap();
                assert_eq!(output, &self.expected);
            },
        );
    }
}

type FilmGrainCall<T, Scale> = fn(&mut [T], &[T], &Scale, &[i16], NoiseParams) -> crate::Result<()>;

impl<T: ReconSample + Eq + core::fmt::Debug> RegisteredFixture for GrainFn<T> {
    fn cases(row: &Row, entry: Option<Self>) {
        let data = GrainRow::new();
        splot_core::with_simd!(row.backend(), simd => data.compare(row, &data.scales[..],
            data.scales.iter().flat_map(|scale| scale.to_le_bytes()),
            |dst, src, scales, noise, params| add_noise_row::<_, _, false>(simd, dst, src, scales, noise, params),
            entry,
        ));
    }
}

macro_rules! luma_fixture {
    ($sample:ty, $narrow:ident) => {
        impl RegisteredFixture for LumaGrainFn<$sample> {
            fn cases(row: &Row, entry: Option<Self>) {
                let data = GrainRow::new();
                splot_core::with_simd!(row.backend(), simd => data.compare(row, &data.table,
                    data.table.iter().copied(),
                    |dst, src, table, noise, params| $narrow::<_, false>(simd, dst, src, table, noise, params),
                    entry,
                ));
            }
        }
    };
}

luma_fixture!(u8, add_luma_noise_u8);
luma_fixture!(u16, add_luma_noise_u16);
