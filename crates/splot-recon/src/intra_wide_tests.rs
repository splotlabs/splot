// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::test_support::native_avx512;
use std::hint::black_box;

const COLORS: [u16; 8] = [3, 1000, 77, 512, 9, 1023, 0, 600];

fn tables(colors: &[u16; 8]) -> ([u8; 16], [u8; 16]) {
    let byte = |shift: u32| -> [u8; 16] {
        core::array::from_fn(|i| colors.get(i).map_or(0, |&color| (color >> shift) as u8))
    };
    (byte(0), byte(8))
}

fn map(len: usize, colors: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 5 + i / 7) % colors) as u8).collect()
}

fn check<P: PaletteSample + Default + Clone + PartialEq + core::fmt::Debug>(wide_samples: bool) {
    let native = native_avx512();
    let (low, high) = tables(&COLORS);
    let high = wide_samples.then_some(high);
    for (len, colors) in [(64, 2), (128, 8), (256, 5), (4096, 8)] {
        let map = map(len, colors);
        let (mut narrow, mut wide) = (vec![P::default(); len], vec![P::default(); len]);
        let (max, wide_max) = baseline_simd!(simd => (
            palette_lanes(simd, low, high, &map, &mut narrow),
            palette_lanes_wide(simd, low, high, &map, &mut wide),
        ));
        assert_eq!((wide_max, &wide), (max, &narrow), "{len} samples");
        assert_eq!(usize::from(max), colors - 1);
        if let Some(simd) = native {
            let mut wide = vec![P::default(); len];
            let palette = P::wide_palette(WideKernels::of(simd));
            assert_eq!(palette(low, high, &map, &mut wide), max);
            assert_eq!(wide, narrow, "native {len} samples");
        }
    }
}

/// The 64-lane lookup writes what the 16-lane lookup writes and returns the
/// same largest index, into bytes and words; on a host with AVX-512 also
/// through the bound kernel pointers.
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
            let arguments = || black_box((low, high, indices.as_slice()));
            splot_core::with_simd!(row.backend(), simd => row.compare(
                (&length.to_string(), &layout), input, initial,
                |output| {
                    let (low, high, indices) = arguments();
                    palette_lanes(simd, low, high, indices, &mut output[1..=length])
                },
                entry.map(|call| move |output: &mut Vec<P>| {
                    let (low, high, indices) = arguments();
                    call(low, high, indices, &mut output[1..=length])
                }),
                |output, max| {
                    assert_eq!(output, &expected);
                    assert_eq!(max, 7);
                },
            ));
        }
    }
}
