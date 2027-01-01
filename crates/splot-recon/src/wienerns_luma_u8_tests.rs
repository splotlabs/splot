// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::test_backend;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_luma_packed_rows() {
    use super::super::{
        CELL_REACH, LUMA_WINDOW_ROWS, LumaTaps, WienerNsLumaFilter, WienerNsLumaScratch,
        filter_luma_cell_groups, prepare_luma_classes, tests::reference_luma,
    };
    use crate::BitDepth;
    use crate::kernel_timing::{Fixture, KernelSource, fingerprint};
    use crate::lr_madd::{
        Classes,
        row_fixture::{Rows, checked_word_rows},
    };
    use crate::restoration_test_pattern::pattern_plane;

    const W: usize = 32;
    const H: usize = 4;
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    const STRIDE: usize = W + 3;
    const PAD: usize = W + 2 * R;
    const GUARD: u8 = 0xa5;
    const LABEL: &str = "recon/wiener-ns-luma/8bit/32x4/packed-cells";
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let samples = pattern_plane::<u8>(PAD, H + 2 * R, BitDepth::Eight, 3, 0x9e37_79b9_7f4a_7c15);
    let rows: [&[u8]; H + 2 * R] = core::array::from_fn(|idx| &samples[idx * PAD..(idx + 1) * PAD]);
    let coeffs = [[1; WIENER_NS_LUMA_COEFFS], [-2; WIENER_NS_LUMA_COEFFS]];
    let cells = [0, 1, 0, 1, 0, 1, 0, 1];
    let layout = LumaSubclassLayout::Cells {
        values: &cells,
        cols: cells.len(),
    };
    let mut flat = FlatChunks::new();
    flat.update(backend, &rows, 0, W);
    assert!(!flat.any());
    let filter = WienerNsLumaFilter {
        width: W,
        height: H,
        output_stride: STRIDE,
        bit_depth: BitDepth::Eight,
        coeffs_by_class: &coeffs,
    };
    let mut prepared = WienerNsLumaScratch::default();
    let (_, pad_w, max_sample, use_eight) =
        prepare_luma_classes(backend, H * STRIDE, &filter, layout, &mut prepared).unwrap();
    let staged = use_eight
        && prepared
            .eight_bit
            .stage(backend, |i| rows.get(i).and_then(|r| r.get(..pad_w)), W, H);
    let _ = staged;
    let mut expected = [GUARD; H * STRIDE + 2];
    reference_luma(&mut expected[1..], &filter, Some(&cells), &rows);
    let hash = fingerprint(
        samples
            .iter()
            .copied()
            .chain(cells)
            .chain(coeffs.into_iter().flatten().flat_map(i16::to_le_bytes)),
    );
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":8,"storage_bits":8,"width":{W},"height":{H},"source_stride":{PAD},"tap_radius":{R},"destination_stride":{STRIDE},"destination_offset":1,"guard":{GUARD},"pixels_per_call":{},"timed_work":"prepared-rows"}}"#,
        W * H,
    );
    let fixture = Fixture {
        workload_id: LABEL,
        descriptor: &desc,
        input_fingerprint: hash,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "wiener.ns.luma.packed.avx2",
        source: KernelSource::NativeSimd("avx2"),
        production_dispatch: false,
    };
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = packed_token(backend) {
        assert!(staged);
        crate::kernel_timing::checked_case(
            LABEL,
            &fixture,
            &mut [GUARD; H * STRIDE + 2],
            |out| {
                packed_rows(
                    token,
                    &prepared.eight_bit,
                    &mut out[1..],
                    STRIDE,
                    (0, H, 0),
                    W,
                    layout,
                    &flat,
                )
            },
            |out, width| {
                assert_eq!(width, W);
                assert_eq!(*out, expected);
            },
        );
    }
    let grouped_desc = desc.replace("prepared-rows", "group-and-filter-rows");
    checked_word_rows::<LumaTaps, LUMA_WINDOW_ROWS, CELL_REACH, _>(
        backend,
        "wiener.ns.luma",
        || Rows {
            window: &rows,
            classes: Classes::Cells {
                cells: &cells,
                table: &prepared.prepared_classes,
            },
            width: W,
            height: H,
            stride: STRIDE,
            max_sample,
        },
        &fixture,
        &grouped_desc,
        &expected,
        |out| {
            filter_luma_cell_groups(
                backend,
                &mut out[1..],
                STRIDE,
                &rows,
                (0, H, 0),
                (0, W),
                &prepared.prepared_classes,
                layout,
                (max_sample, &flat),
            )
            .unwrap()
                == W
        },
    );
}

#[test]
fn narrow_row_and_kernel_vectors_match_scalar_oracle() {
    const MIN: [i16; WIENER_NS_LUMA_COEFFS] = [
        -24, -24, -14, -14, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8,
    ];
    const K: [u32; WIENER_NS_LUMA_COEFFS] = [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4];
    for len in [1usize, 15, 16, 31, 32, 33, 64] {
        let base: Vec<u16> = (0..len)
            .map(|idx| [255, 0, (idx * 37 % 256) as u16][idx % 3])
            .collect();
        for spike in [None, Some(0), Some(len - 1)] {
            let mut row = base.clone();
            if let Some(at) = spike {
                row[at] = 256 + at as u16;
            }
            let mut staged = vec![7u8; len + 1];
            assert_eq!(
                baseline_simd!(simd => narrow_row_lanes(simd, &mut staged[..len], &row)),
                spike.is_none()
            );
            if spike.is_none() {
                assert!(
                    staged[..len]
                        .iter()
                        .zip(&row)
                        .all(|(&got, &want)| u16::from(got) == want)
                );
            }
            assert_eq!(staged[len], 7);
        }
    }
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |limit: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % limit
    };
    let r = WIENER_NS_LUMA_TAP_RADIUS;
    let mut luma = EightBitLuma::default();
    for case in 0..24 {
        let (width, height) = (
            [16, 32, 48, 64, 80, 40, 128][case % 7],
            1 + next(8) as usize,
        );
        let coeffs: Vec<[i16; WIENER_NS_LUMA_COEFFS]> = if case == 1 {
            (0..16)
                .map(|class| [39, 39, 17, 0, class, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                .collect()
        } else {
            (0..=next(16))
                .map(|_| {
                    let style = next(4);
                    core::array::from_fn(|tap| {
                        let span = 1u64 << K[tap];
                        MIN[tap] + [0, span - 1, next(span), next(span)][style as usize] as i16
                    })
                })
                .collect()
        };
        let rows: Vec<Vec<u16>> = (0..height + 2 * r)
            .map(|row| {
                (0..width + 2 * r)
                    .map(|col| match case % 4 {
                        0 => 0,
                        1 => 255,
                        2 => {
                            if (row + col) & 1 == 0 {
                                0
                            } else {
                                255
                            }
                        }
                        _ => next(256) as u16,
                    })
                    .collect()
            })
            .collect();
        let cols = width / 4;
        let values: Vec<u8> = (0..cols * height.div_ceil(4))
            .map(|_| next(coeffs.len() as u64) as u8)
            .collect();
        let layout = if case.is_multiple_of(2) {
            LumaSubclassLayout::Uniform
        } else {
            LumaSubclassLayout::Cells {
                values: &values,
                cols,
            }
        };
        assert!(luma.stage(
            test_backend(),
            |idx| rows.get(idx).map(Vec::as_slice),
            width,
            height
        ));
        let bytes: Vec<Vec<u8>> = rows
            .iter()
            .map(|r| r.iter().map(|&v| v as u8).collect())
            .collect();
        let byte_row = |i| bytes.get(i).map(Vec::as_slice);
        let mut byte_luma = EightBitLuma::default();
        assert!(byte_luma.stage(test_backend(), byte_row, width, height));
        for (src, staged) in bytes.iter().zip(&byte_luma.staged) {
            assert_eq!(src, &staged[..src.len()]);
        }
        let prepared = luma.prepare(test_backend(), width, &coeffs);
        if case == 1 && packed_token(test_backend()).is_some() {
            assert!(prepared);
        }
        if !prepared {
            continue;
        }
        #[cfg(target_arch = "x86_64")]
        let backends = [
            Some(test_backend()),
            crate::wide_kernels::test_support::avx512_backend(),
        ];
        #[cfg(not(target_arch = "x86_64"))]
        let backends = [Some(test_backend())];
        for backend in backends.into_iter().flatten() {
            let mut output = vec![0u8; width * height];
            let (mut flat, empty_flat) = (FlatChunks::new(), FlatChunks::new());
            for first in (0..height).step_by(4) {
                let end = (first + 4).min(height);
                let win_rows: Vec<&[u16]> =
                    rows[first..end + 2 * r].iter().map(Vec::as_slice).collect();
                if case >= 16 {
                    flat.update(backend, &win_rows, first, width);
                }
                let done = luma.filter_cell_rows(
                    backend,
                    &mut output[first * width..],
                    width,
                    (first, end, first),
                    width,
                    layout,
                    if case >= 16 { &flat } else { &empty_flat },
                );
                assert!(case != 1 || done == width);
                #[cfg(target_arch = "x86_64")]
                if backend.avx512_v4().is_some() && width >= 64 {
                    assert_eq!(done, width & !63);
                }
                let filter = super::super::WienerNsLumaFilter {
                    width: done,
                    height: end - first,
                    output_stride: width,
                    bit_depth: crate::BitDepth::Eight,
                    coeffs_by_class: &coeffs,
                };
                let mut want = vec![0u16; (end - first) * width];
                let cell_slice = match layout {
                    LumaSubclassLayout::Cells { values, cols } => {
                        Some(&values[(first / 4) * cols..])
                    }
                    LumaSubclassLayout::Uniform => None,
                };
                super::super::tests::reference_luma(&mut want, &filter, cell_slice, &win_rows);
                assert!((0..end - first).all(|row| {
                    (0..done).all(|col| {
                        u16::from(output[(first + row) * width + col]) == want[row * width + col]
                    })
                }));
            }
        }
    }
}
