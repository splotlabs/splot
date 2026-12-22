// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::test_support::avx512_backend;
use std::hint::black_box;

const COLORS: [u16; 8] = [3, 1000, 77, 512, 9, 1023, 0, 600];

fn tables(colors: &[u16; 8]) -> ([u8; 16], [u8; 16]) {
    let byte =
        |shift: u32| core::array::from_fn(|i| colors.get(i).map_or(0, |&c| (c >> shift) as u8));
    (byte(0), byte(8))
}

fn map(len: usize, colors: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 5 + i / 7) % colors) as u8).collect()
}

fn check<P: PaletteSample + crate::ReconSample + Default + Clone + PartialEq + core::fmt::Debug>(
    wide_samples: bool,
) {
    let native = avx512_backend().and_then(splot_core::simd::SimdBackend::avx512_v4);
    let (low, high) = tables(&COLORS);
    let high = wide_samples.then_some(high);
    for (len, colors) in [
        (16, 4),
        (32, 7),
        (48, 8),
        (64, 2),
        (128, 8),
        (256, 5),
        (4096, 8),
    ] {
        for pat in 0..4u8 {
            let indices: Vec<u8> = match pat {
                0 => vec![0; len],
                1 => vec![(colors - 1) as u8; len],
                2 => (0..len)
                    .map(|i| if i % 2 == 0 { 0 } else { (colors - 1) as u8 })
                    .collect(),
                _ => map(len, colors),
            };
            let expected: Vec<P> = indices
                .iter()
                .map(|&idx| {
                    let color = COLORS[usize::from(idx)];
                    P::try_from_u16(if wide_samples { color } else { color & 255 }).unwrap()
                })
                .collect();
            let expected_max = indices.iter().copied().max().unwrap_or(0);
            let mut narrow = vec![P::default(); len];
            let max = baseline_simd!(simd => palette_lanes(simd, low, high, &indices, &mut narrow));
            assert_eq!(
                (max, &narrow),
                (expected_max, &expected),
                "{len} samples pat {pat}"
            );
            if len.is_multiple_of(64)
                && let Some(v4) = native
            {
                let mut wide = vec![P::default(); len];
                assert_eq!(P::run_palette_v4(v4, low, high, &indices, &mut wide), max);
                assert_eq!(wide, narrow, "native {len} samples pat {pat}");
            }
        }
    }
    for len in [16usize, 48, 64, 128, 256] {
        for bad_idx in [8u8, 128, 255] {
            for pos in [0, 15, 16, 31, 32, 63, len - 1] {
                if pos >= len {
                    continue;
                }
                let mut indices = map(len, 8);
                indices[pos] = bad_idx;
                let mut narrow = vec![P::default(); len];
                let max =
                    baseline_simd!(simd => palette_lanes(simd, low, high, &indices, &mut narrow));
                assert_eq!(max, bad_idx, "bad_idx {bad_idx} at {pos}/{len}");
                if len.is_multiple_of(64)
                    && let Some(v4) = native
                {
                    let mut wide = vec![P::default(); len];
                    assert_eq!(
                        P::run_palette_v4(v4, low, high, &indices, &mut wide),
                        bad_idx,
                        "native bad_idx {bad_idx} at {pos}/{len}"
                    );
                    assert_eq!(wide, narrow, "native out bad_idx {bad_idx} at {pos}/{len}");
                }
            }
        }
    }
}

#[test]
fn wide_palette_lookup_matches_the_16_lane_lookup() {
    check::<u8>(false);
    check::<u16>(true);
}

impl<P: PaletteSample + crate::ReconSample + Eq + core::fmt::Debug>
    crate::wide_kernels::catalog::RegisteredFixture for crate::wide_kernels::PaletteFn<P>
{
    fn cases(row: &crate::wide_kernels::catalog::Row, entry: Option<Self>) {
        let words = P::MAX_VALUE > 255;
        let (low, high) = tables(&COLORS);
        let high = words.then_some(high);
        for length in [64, 128, 192, 256, 1024, 4096] {
            let indices = map(length, 8);
            let input = crate::kernel_timing::fingerprint(
                indices
                    .iter()
                    .copied()
                    .chain(low)
                    .chain(high.into_iter().flatten()),
            );
            let initial = vec![P::try_from_u16(P::MAX_VALUE).unwrap(); length + 2];
            let mut expected = initial.clone();
            for (dst, &index) in expected[1..=length].iter_mut().zip(&indices) {
                let color = COLORS[usize::from(index)];
                *dst = P::try_from_u16(if words { color } else { color & 255 }).unwrap();
            }
            let layout = format!(
                r#""sample_type":"{}","bit_depth":{},"shape":[{length}],"destination_offset":1,"destination_length":{},"guard":{},"pixels_per_call":{length}"#,
                P::TYPE_NAME,
                if words { 10 } else { 8 },
                length + 2,
                P::MAX_VALUE
            );
            let args = || black_box((low, high, indices.as_slice()));
            splot_core::with_simd!(row.backend(), simd => row.compare(
                (&length.to_string(), &layout), input, initial,
                |out| { let (l, h, idx) = args(); palette_lanes(simd, l, h, idx, &mut out[1..=length]) },
                entry.map(|call| move |out: &mut Vec<P>| { let (l, h, idx) = args(); call(l, h, idx, &mut out[1..=length]) }),
                |out, max| assert_eq!((out, max), (&expected, 7)),
            ));
        }
    }
}
