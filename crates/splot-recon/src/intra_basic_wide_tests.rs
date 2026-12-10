// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::WideKernels;
use crate::wide_kernels::test_support::native_avx512;
use std::hint::black_box;

fn inputs<T: ReconSample>(width: usize, max: u32) -> (Vec<T>, Vec<T>, u16) {
    let mut state = 0x9e37_79b9_u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        T::try_from_u16(((state >> 8) % (max + 1)) as u16).unwrap()
    };
    let left = (0..64).map(|_| next()).collect();
    let above = (0..width).map(|_| next()).collect();
    (left, above, (max / 3) as u16)
}

fn check<O: IntraLaneSample + PartialEq + core::fmt::Debug>(max: u32, extreme: bool) {
    let native = native_avx512();
    for (log2_width, log2_height) in [(5u8, 3u8), (5, 6), (6, 4), (6, 6)] {
        let (width, height) = (1usize << log2_width, 1usize << log2_height);
        let size = IntraRectBlockSize::new(log2_width, log2_height).unwrap();
        let (mut left, mut above, mut top_left) = inputs::<O>(width, max);
        if extreme {
            let edge = |index: usize| {
                O::from_lane(if index.is_multiple_of(3) {
                    max as u16
                } else {
                    0
                })
            };
            left = (0..64).map(edge).collect();
            above = (1..=width).map(edge).collect();
            top_left = max as u16;
        }
        let stride = width + 3;
        let len = stride * (height - 1) + width;
        let (mut narrow, mut wide) = (vec![O::default(); len], vec![O::default(); len]);
        baseline_simd!(simd => {
            paeth_rows(simd, size, &left, &above, top_left, &mut narrow, stride);
            paeth_rows_wide(simd, size, (&left, &above, top_left), &mut wide, stride);
        });
        assert_eq!(wide, narrow, "{width}x{height}");
        if let Some(simd) = native {
            let mut wide = vec![O::default(); len];
            let paeth = O::wide_paeth(WideKernels::of(simd));
            paeth(size, (&left, &above, top_left), &mut wide, stride);
            assert_eq!(wide, narrow, "native {width}x{height}");
        }
    }
}

/// The 32-lane rows write what the 16-lane rows write, into bytes and
/// words, on random and extreme edges; on a host with AVX-512 also through
/// the bound kernel pointers.
#[test]
fn wide_paeth_rows_match_the_16_lane_rows() {
    for extreme in [false, true] {
        check::<u8>(255, extreme);
        check::<u16>(1023, extreme);
    }
}

impl<O: IntraLaneSample + Eq + core::fmt::Debug> crate::wide_kernels::catalog::RegisteredFixture
    for crate::wide_kernels::PaethFn<O>
{
    fn cases(row: &crate::wide_kernels::catalog::Row, entry: Option<Self>) {
        use crate::kernel_timing::fingerprint;
        for (log_width, log_height) in [(5, 3), (5, 5), (6, 4), (6, 6)] {
            let size = IntraRectBlockSize::new(log_width, log_height).unwrap();
            let (width, height) = (size.width(), size.height());
            let stride = width + 3;
            let length = 2 + stride * height;
            let depth = if O::MAX_VALUE == 255 { 8 } else { 10 };
            let (left, above, corner) = inputs::<O>(width, (1 << depth) - 1);
            let edges = (&left[..height], above.as_slice(), corner);
            let input = fingerprint(
                edges
                    .0
                    .iter()
                    .chain(edges.1)
                    .flat_map(|x| x.to_u16().to_le_bytes())
                    .chain(corner.to_le_bytes()),
            );
            let guard = O::from_lane(O::MAX_VALUE);
            let initial = vec![guard; length];
            let mut expected = initial.clone();
            for (r, &left) in edges.0.iter().enumerate() {
                for (c, &above) in edges.1.iter().enumerate() {
                    expected[1 + stride * r + c] =
                        predict_paeth_sample(left, above, O::from_lane(corner));
                }
            }
            let layout = format!(
                r#""sample_type":"{}","bit_depth":{depth},"shape":[{width},{height}],"destination_stride":{stride},"destination_offset":1,"destination_length":{length},"guard":{},"pixels_per_call":{}"#,
                O::TYPE_NAME,
                O::MAX_VALUE,
                width * height
            );
            let arguments = || black_box((size, edges, stride));
            splot_core::with_simd!(row.backend(), simd => row.compare(
                (&format!("{width}x{height}"), &layout), input, initial,
                |output| {
                    let (size, (left, above, corner), stride) = arguments();
                    paeth_rows(simd, size, left, above, corner, &mut output[1..], stride);
                },
                entry.map(|call| move |output: &mut Vec<O>| {
                    let (size, edges, stride) = arguments();
                    call(size, edges, &mut output[1..], stride);
                }),
                |output, ()| assert_eq!(output, &expected),
            ));
        }
    }
}
