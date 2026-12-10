// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::WIENER_NS_CONFIG_Y_PAIRS;
use super::*;
use crate::test_backend;

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_luma_packed_rows() {
    use super::super::{
        CELL_REACH, LUMA_WINDOW_ROWS, LumaTaps, WienerNsLumaFilter, WienerNsLumaScratch,
        filter_luma_cell_groups, prepare_luma_padded, tests::reference_luma,
    };
    use crate::BitDepth;
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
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
    let backend = resolved.backend();
    let (implementation, source) = if cfg!(target_arch = "x86_64") {
        (
            "wiener.ns.luma.packed.avx2",
            KernelSource::NativeSimd("avx2"),
        )
    } else {
        (
            "wiener.ns.luma.paired.neon",
            KernelSource::GenericSimd("neon"),
        )
    };
    let depth = BitDepth::Eight;
    let samples = pattern_plane::<u8>(PAD, H + 2 * R, depth, 3, 0x9e37_79b9_7f4a_7c15);
    let rows: [&[u8]; H + 2 * R] = core::array::from_fn(|i| &samples[i * PAD..(i + 1) * PAD]);
    let coeffs = [[1; WIENER_NS_LUMA_COEFFS], [-2; WIENER_NS_LUMA_COEFFS]];
    let cells = [0, 1, 0, 1, 0, 1, 0, 1];
    let by_sample: [usize; W * H] = core::array::from_fn(|i| usize::from(cells[i % W / 4]));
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
        bit_depth: depth,
        coeffs_by_class: &coeffs,
        subclasses: Some(&by_sample),
    };
    let mut prepared = WienerNsLumaScratch::default();
    let context = prepare_luma_padded(
        backend,
        H * STRIDE,
        &filter,
        (&rows, 0),
        layout,
        &mut prepared,
    )
    .unwrap();
    let mut expected = [GUARD; H * STRIDE + 2];
    reference_luma(&mut expected[1..], &filter, &rows);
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
        implementation,
        source,
        production_dispatch: false,
    };
    if let Some(token) = packed_token(backend) {
        assert!(context.eight_bit);
        checked_case(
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
            max_sample: context.max_sample,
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
                (context.max_sample, &flat),
            )
            .unwrap()
                == W
        },
    );
}

/// Rows of every width 1..=64, in range and with one sample above 255
/// at each position, narrow like the per-sample `as u8` oracle.
#[test]
fn narrow_row_matches_the_sample_oracle() {
    for len in 1..=64 {
        let row: Vec<u16> = (0..len)
            .map(|i| [255, 0, (i * 37 % 256) as u16][i % 3])
            .collect();
        for spike in [None].into_iter().chain((0..len).map(Some)) {
            let mut row = row.clone();
            if let Some(at) = spike {
                row[at] = 256 + at as u16;
            }
            let mut staged = vec![7u8; len + 1];
            let fits = baseline_simd!(simd => narrow_row_lanes(simd, &mut staged[..len], &row));
            assert_eq!(fits, spike.is_none(), "{len} {spike:?}");
            if spike.is_none() {
                let want: Vec<u8> = row.iter().map(|&sample| sample as u8).collect();
                assert_eq!(&staged[..len], &want[..], "{len}");
            }
            assert_eq!(staged[len], 7, "{len}");
        }
    }
}

/// Every vector the kernel fills holds the § 7.20.3 sum of its class,
/// for random and extreme classes, cell maps, samples, and widths. On
/// aarch64 every class prepares and every whole vector is filled.
#[test]
fn kernel_vectors_match_the_scalar_sum() {
    const MIN: [i16; WIENER_NS_LUMA_COEFFS] = [
        -24, -24, -14, -14, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8,
    ];
    const K: [u32; WIENER_NS_LUMA_COEFFS] = [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |limit: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % limit
    };
    let r = WIENER_NS_LUMA_TAP_RADIUS;
    let mut luma = EightBitLuma::default();
    let mut filled = 0;
    for case in 0..60 {
        let width = [16, 32, 48, 64, 80, 40, 128][case % 7];
        let height = 1 + next(12) as usize;
        let coeffs: Vec<[i16; WIENER_NS_LUMA_COEFFS]> = if case == 1 {
            (0..16)
                .map(|class| [39, 39, 17, 0, class, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                .collect()
        } else {
            (0..=next(16))
                .map(|_| {
                    let style = next(4);
                    core::array::from_fn(|j| {
                        let span = 1u64 << K[j];
                        MIN[j] + [0, span - 1, next(span), next(span)][style as usize] as i16
                    })
                })
                .collect()
        };
        let rows: Vec<Vec<u16>> = (0..height + 2 * r)
            .map(|_| {
                let style = next(3);
                (0..width + 2 * r)
                    .map(|_| match style {
                        0 => [0, 255][next(2) as usize],
                        _ => next(256) as u16,
                    })
                    .collect()
            })
            .collect();
        let cols = width / 4;
        let values: Vec<u8> = (0..cols * height.div_ceil(4))
            .map(|_| next(coeffs.len() as u64) as u8)
            .collect();
        let layout = if case % 2 == 0 {
            LumaSubclassLayout::Uniform
        } else {
            LumaSubclassLayout::Cells {
                values: &values,
                cols,
            }
        };
        assert!(luma.stage(
            test_backend(),
            |index| rows.get(index).map(Vec::as_slice),
            width,
            height
        ));
        let prepared = luma.prepare(test_backend(), width, &coeffs, layout);
        #[cfg(target_arch = "aarch64")]
        assert!(prepared, "case {case}");
        if case == 1 && packed_token(test_backend()).is_some() {
            assert!(prepared);
        }
        if !prepared {
            continue;
        }
        let mut output = vec![0u8; width * height];
        for first in (0..height).step_by(4) {
            let end = (first + 4).min(height);
            let done = luma.filter_cell_rows(
                test_backend(),
                &mut output[first * width..],
                width,
                (first, end, first),
                width,
                layout,
                &FlatChunks::new(),
            );
            #[cfg(target_arch = "aarch64")]
            assert_eq!(done, width / 16 * 16, "case {case}");
            if case == 1 {
                assert_eq!(done, width);
            }
            filled += done;
            for y in first..end {
                for x in 0..done {
                    let class = match layout {
                        LumaSubclassLayout::Cells { values, cols } => {
                            usize::from(values[(y / 4) * cols + x / 4])
                        }
                        _ => 0,
                    };
                    let c = &coeffs[class];
                    let at = |dy: isize, dx: isize| {
                        i32::from(
                            rows[r.wrapping_add_signed(dy) + y][r.wrapping_add_signed(dx) + x],
                        )
                    };
                    let sum: i32 = c.iter().map(|&c| i32::from(c)).sum();
                    let mut total = (128 - 2 * sum) * at(0, 0) + 64;
                    for &(dy, dx, j) in &WIENER_NS_CONFIG_Y_PAIRS {
                        total += i32::from(c[j]) * (at(dy, dx) + at(-dy, -dx));
                    }
                    let expected = (total >> 7).clamp(0, 255) as u8;
                    assert_eq!(output[y * width + x], expected, "case {case} ({x}, {y})");
                }
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    assert!(filled > 0);
    let _ = filled;
}
