// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::wide_kernels::{WideKernels, test_support::native_avx512};
use std::hint::black_box;

fn inputs<T: ReconSample>(width: usize, max: u32) -> (Vec<T>, Vec<T>, u16) {
    let mut state = 0x9e37_79b9_u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        T::try_from_u16(((state >> 8) % (max + 1)) as u16).unwrap()
    };
    (
        (0..64).map(|_| next()).collect(),
        (0..width).map(|_| next()).collect(),
        (max / 3) as u16,
    )
}

fn rows<O>(out: &mut [O], [stride, width, height]: [usize; 3]) -> PlaneMut<'_, O> {
    PlaneMut::new(out, stride, width, height).unwrap()
}

fn check<O: IntraLaneSample + PartialEq + core::fmt::Debug>(max: u32) {
    let native = native_avx512();
    for (lw, lh) in [(5u8, 3u8), (5, 6), (6, 4), (6, 6)] {
        let (width, height) = (1usize << lw, 1usize << lh);
        let size = IntraRectBlockSize::new(lw, lh).unwrap();
        let (stride, len) = (width + 3, (width + 3) * (height - 1) + width);
        for pat in 0..4u8 {
            let (left, above, top_left) = match pat {
                0 => (vec![O::from_lane(0); 64], vec![O::from_lane(0); width], 0),
                1 => (
                    vec![O::from_lane(max as u16); 64],
                    vec![O::from_lane(max as u16); width],
                    max as u16,
                ),
                2 => {
                    let edge =
                        |i: usize| O::from_lane(if i.is_multiple_of(2) { max as u16 } else { 0 });
                    (
                        (0..64).map(edge).collect(),
                        (1..=width).map(edge).collect(),
                        max as u16,
                    )
                }
                _ => inputs::<O>(width, max),
            };
            let (mut narrow, mut wide) = (vec![O::default(); len], vec![O::default(); len]);
            baseline_simd!(simd => {
                paeth_rows(simd, size, &left, &above, top_left, rows(&mut narrow, [stride, width, height]));
                paeth_rows_wide(simd, size, (&left, &above, top_left), rows(&mut wide, [stride, width, height]));
            });
            assert_eq!(wide, narrow, "{width}x{height} pat {pat}");
            if let Some(simd) = native {
                let mut wide = vec![O::default(); len];
                O::wide_paeth(WideKernels::of(simd))(
                    size,
                    (&left, &above, top_left),
                    rows(&mut wide, [stride, width, height]),
                );
                assert_eq!(wide, narrow, "native {width}x{height} pat {pat}");
            }
        }
    }
}

#[test]
fn wide_paeth_rows_match_the_16_lane_rows() {
    check::<u8>(255);
    check::<u16>(1023);
}

impl<O: IntraLaneSample + Eq + core::fmt::Debug> crate::wide_kernels::catalog::RegisteredFixture
    for crate::wide_kernels::PaethFn<O>
{
    fn cases(row: &crate::wide_kernels::catalog::Row, entry: Option<Self>) {
        use crate::kernel_timing::fingerprint;
        for (lw, lh) in [(5, 3), (5, 5), (6, 4), (6, 6)] {
            let size = IntraRectBlockSize::new(lw, lh).unwrap();
            let (width, height) = (size.width(), size.height());
            let (stride, length, depth) = (
                width + 3,
                2 + (width + 3) * height,
                if O::MAX_VALUE == 255 { 8 } else { 10 },
            );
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
            let initial = vec![O::from_lane(O::MAX_VALUE); length];
            let mut expected = initial.clone();
            for (r, &l) in edges.0.iter().enumerate() {
                for (c, &a) in edges.1.iter().enumerate() {
                    expected[1 + stride * r + c] =
                        super::tests::predict_paeth_sample(l, a, O::from_lane(corner));
                }
            }
            let layout = format!(
                r#""sample_type":"{}","bit_depth":{depth},"shape":[{width},{height}],"destination_stride":{stride},"destination_offset":1,"destination_length":{length},"guard":{},"pixels_per_call":{}"#,
                O::TYPE_NAME,
                O::MAX_VALUE,
                width * height
            );
            let args = || black_box((size, edges, stride));
            splot_core::with_simd!(row.backend(), simd => row.compare(
                (&format!("{width}x{height}"), &layout), input, initial,
                |out| { let (sz, (l, a, c), st) = args(); paeth_rows(simd, sz, l, a, c, rows(&mut out[1..], [st, width, height])); },
                entry.map(|call| move |out: &mut Vec<O>| { let (sz, ed, st) = args(); call(sz, ed, rows(&mut out[1..], [st, width, height])); }),
                |out, ()| assert_eq!(out, &expected),
            ));
        }
    }
}
