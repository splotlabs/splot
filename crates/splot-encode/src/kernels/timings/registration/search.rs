// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::ReconSample;

use super::super::{bytes, samples};
use super::*;
use crate::kernels::colours::{colours_kernel, colours_scalar};
use crate::kernels::hash;

pub(super) fn register(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    match depth {
        BitDepth::Eight => sample_cases(depth, &bytes(source), &bytes(prediction)),
        BitDepth::Ten => sample_cases(depth, source, prediction),
    }
    palette(depth, source);
    cfl_selection(depth);
}

fn sample_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    compound_terms(depth, source, prediction);
    nearest_cases(depth, source);
    hashes(depth, source);
}

fn compound_terms<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    let backend = crate::test_simd_backend();
    let sample_bytes = size_of::<T>();
    let close: [T; 64] = std::array::from_fn(|i| {
        T::try_from_u16(prediction[i].to_u16().saturating_sub((i % 2) as u16)).unwrap()
    });
    for (suffix, w, h, p1) in [
        ("", 16, 16, &source[1..257]),
        ("/4x4", 4, 4, &source[1..17]),
        ("/8x8", 8, 8, &source[1..65]),
        ("/8x8/nearby", 8, 8, &close[..]),
    ] {
        let (dims, n, stride) = (BlockDims::new(w, h).unwrap(), w * h, w + 3);
        let (s, p0) = (&source[..stride * h], &prediction[..n]);
        let initial = || std::array::from_fn(|_| vec![i32::MAX; n + 1]);
        let case = Workload::new(
            depth,
            &format!("compound_terms{suffix}"),
            "compound-terms",
            format_args!(
                r#""block":[{w},{h}],"source_stride":{stride},"sample_bytes":{sample_bytes},"output_sample_bytes":4,"guard":{},"pixels_per_call":{n},"input_pattern":"{suffix}""#,
                i32::MAX
            ),
            || {
                fingerprint(
                    s.iter()
                        .chain(p0)
                        .chain(p1)
                        .flat_map(|x| x.to_u16().to_le_bytes())
                        .chain(initial().into_iter().flatten().flat_map(i32::to_le_bytes)),
                )
            },
        );
        pair!(
            case,
            "encoder-compound-terms",
            initial,
            |kernel, [de, ee]| {
                kernel.compound_terms(
                    backend,
                    (black_box(s), stride),
                    (black_box(p0), black_box(p1)),
                    dims,
                    &mut de[..n],
                    &mut ee[..n],
                )
            }
        );
    }
}

fn block_colours<T: ReconSample>(depth: BitDepth, name: &str, values: &[T]) {
    let backend = crate::simd_backend();
    let (n, sample_bytes) = (values.len(), size_of::<T>());
    let case = Workload::new(
        depth,
        &format!("block_colours/{name}"),
        "block-colours",
        format_args!(
            r#""samples":{n},"sample_bytes":{sample_bytes},"limit":8,"pixels_per_call":{n},"pattern":"{name}""#
        ),
        || fingerprint(values.iter().flat_map(|x| x.to_u16().to_le_bytes())),
    );
    case.pair(
        "encoder-block-colours",
        || (),
        |()| colours_scalar(black_box(values), 8),
        |()| {
            let block = black_box(values);
            encode_simd!(backend, simd => colours_kernel(simd, block, 8))
        },
    );
}

fn palette(depth: BitDepth, source: &[u16]) {
    let four = source[..64]
        .iter()
        .map(|x| (x % 4) * 63)
        .collect::<Vec<_>>();
    let single = [source[0]; 17];
    let late: [u16; 65] = std::array::from_fn(|i| if i < 56 { 0 } else { (i - 55) as u16 });
    for (name, values) in [
        ("many", &source[..64]),
        ("many/60", &source[..60]),
        ("four", &four[..]),
        ("single/17", &single[..]),
        ("late-limit/65", &late[..]),
    ] {
        match depth {
            BitDepth::Eight => block_colours(depth, name, &bytes(values)),
            BitDepth::Ten => block_colours(depth, name, values),
        }
    }
}

fn nearest_cases<T: ReconSample>(depth: BitDepth, source: &[T]) {
    let max = depth.max_sample();
    nearest(depth, "/duplicate/17", &source[..17], &[0, 0, max, max]);
    nearest(depth, "/2", &source[..2], &[0, max]);
    for count in [2, 4, 8] {
        let palette: Vec<_> = (0..count)
            .map(|i| (i as u32 * u32::from(max) / (count - 1) as u32) as u16)
            .collect();
        for len in [15, 16, 17, 64, 256] {
            nearest(
                depth,
                &format!("/sorted{count}/{len}"),
                &source[..len],
                &palette,
            );
        }
    }
}

fn nearest<T: ReconSample>(depth: BitDepth, suffix: &str, values: &[T], palette: &[u16]) {
    let (n, sample_bytes) = (values.len(), size_of::<T>());
    let initial = || vec![u8::MAX; n + 1];
    let case = Workload::new(
        depth,
        &format!("nearest_colours{suffix}"),
        "nearest-colours",
        format_args!(
            r#""samples":{n},"colours":{},"sample_bytes":{sample_bytes},"output_sample_bytes":1,"pixels_per_call":{n},"guard":255"#,
            palette.len()
        ),
        || {
            fingerprint(
                values
                    .iter()
                    .map(|x| x.to_u16())
                    .chain(palette.iter().copied())
                    .flat_map(u16::to_le_bytes)
                    .chain(initial()),
            )
        },
    );
    let id = Implementation::with_v4(
        "encoder-palette-midpoints",
        depth == BitDepth::Ten && n >= 64,
    );
    let backend = crate::test_simd_backend();
    pair!(case, id, initial, |kernel, dst| {
        kernel.nearest_colours(
            backend,
            black_box(values),
            black_box(palette),
            &mut dst[..n],
        );
    });
}

fn hashes<T: ReconSample>(depth: BitDepth, source: &[T]) {
    let backend = crate::simd_backend();
    let sample_bytes = size_of::<T>();
    let hash_words: Vec<_> = source.iter().map(|x| u32::from(x.to_u16())).collect();
    for (suffix, n, offset) in [
        ("", 256, 0),
        ("/57", 57, 0),
        ("/5", 5, 0),
        ("/7", 7, 0),
        ("/8", 8, 0),
        ("/9", 9, 0),
        ("/9/offset", 9, 3),
    ] {
        let row = &source[offset..][..n + 7];
        let initial = || vec![u32::MAX; n + 1];
        let row_case = Workload::new(
            depth,
            &format!("row_hashes{suffix}"),
            "row-hashes",
            format_args!(
                r#""columns":{n},"input_samples":{},"sample_bytes":{sample_bytes},"output_sample_bytes":4,"offset":{offset},"guard":{}"#,
                row.len(),
                u32::MAX
            ),
            || {
                fingerprint(
                    row.iter()
                        .flat_map(|x| x.to_u16().to_le_bytes())
                        .chain(initial().into_iter().flat_map(u32::to_le_bytes)),
                )
            },
        );
        row_case.entry(
            "encoder-row-hashes",
            initial,
            |dst| ScalarKernels.row_hashes(black_box(row), &mut dst[..n]),
            |dst| encode_simd!(backend, simd => hash::hash_row_8(simd, black_box(row), &mut dst[..n])),
        );
        let words = if offset == 0 {
            None
        } else {
            Some(std::array::from_fn::<_, 8, _>(|y| {
                let mut out = vec![0; n];
                ScalarKernels.row_hashes(&source[y * 32 + offset..][..n + 7], &mut out);
                out
            }))
        };
        let rows = core::array::from_fn(|y| {
            words
                .as_ref()
                .map_or_else(|| &hash_words[y * n..][..n], |full| full[y].as_slice())
        });
        let column = Workload::new(
            depth,
            &format!("column_hashes{suffix}"),
            "column-hashes",
            format_args!(
                r#""columns":{n},"rows":8,"sample_bytes":4,"guard":{},"full_hash_words":{}"#,
                u32::MAX,
                offset != 0
            ),
            || {
                fingerprint(
                    rows.iter()
                        .copied()
                        .flatten()
                        .copied()
                        .chain(initial())
                        .flat_map(u32::to_le_bytes),
                )
            },
        );
        column.entry(
            "encoder-column-hashes",
            initial,
            |dst| ScalarKernels.column_hashes(black_box(rows), &mut dst[..n]),
            |dst| encode_simd!(backend, simd => hash::hash_col_8(simd, black_box(rows), &mut dst[..n])),
        );
    }
}

fn cfl_selection(depth: BitDepth) {
    for (chroma, name) in [
        (crate::PixelFormat::Yuv420, "420"),
        (crate::PixelFormat::Yuv422, "422"),
    ] {
        let selector = format!("cfl_filter_selection/{name}");
        let frame = crate::cfl_filter::sited_frame(chroma, 1, depth);
        let sample_bytes = 1 + usize::from(depth != BitDepth::Eight);
        let case = |selector: &str, operation| {
            Workload::new(
                depth,
                selector,
                operation,
                format_args!(
                    r#""luma_shape":[64,48],"chroma":"{name}","sample_bytes":{sample_bytes},"pattern":"sited-filter-1","tables":"shared-decoder","includes_scratch_allocation":false"#
                ),
                || {
                    fingerprint(
                        frame
                            .samples()
                            .iter()
                            .flatten()
                            .flat_map(|x| x.to_le_bytes()),
                    )
                },
            )
        };
        let backend = crate::test_simd_backend();
        case(&format!("cfl_costs/{name}"), "cfl-costs").entry(
            "encoder-cfl-costs",
            || (),
            |()| ScalarKernels.cfl_costs(backend, black_box(&frame)),
            |()| kernels().cfl_costs(backend, black_box(&frame)),
        );
        case(&selector, "cfl-filter-selection").variant(
            "",
            Implementation::new("encoder-cfl-filter-selection", KernelSource::Composite),
            || (),
            |()| crate::cfl_filter::cfl_ds_filter(backend, black_box(&frame)),
            |()| 1,
        );
    }
}

fn half_rows<T: ReconSample + Debug + PartialEq>(depth: BitDepth, top: &[T], bottom: &[T]) {
    let backend = crate::simd_backend();
    let sample_bytes = size_of::<T>();
    for (suffix, n) in [("", 256usize), ("/15", 15), ("/16", 16), ("/17", 17)] {
        let count = n.div_ceil(2);
        let (a, b) = (&top[..n], &bottom[..n]);
        let initial = || vec![T::try_from_u16(T::MAX_VALUE).unwrap(); count + 1];
        let case = Workload::new(
            depth,
            &format!("half_row{suffix}"),
            "half-row",
            format_args!(
                r#""input_width":{n},"output_width":{count},"sample_bytes":{sample_bytes},"pixels_per_call":{count},"edge":"repeat-last","guard":{},"seeds":[1,17]"#,
                T::MAX_VALUE
            ),
            || {
                let samples = a.iter().chain(b).copied().chain(initial());
                fingerprint(samples.flat_map(|x| x.to_u16().to_le_bytes()))
            },
        );
        case.variant(
            "",
            "encoder-half-row",
            initial,
            |dst| {
                crate::kernels::encode_simd!(backend, simd => {
                    motion::half_row(simd, black_box(a), black_box(b), &mut dst[..count]);
                });
            },
            |dst| motion::half_row_scalar(a, b, &mut dst[..count]),
        );
    }
}

pub(super) fn motion_cases(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let (top, bottom) = (&source[..256], samples(256, depth, 17));
    match depth {
        BitDepth::Eight => half_rows(depth, &bytes(top), &bytes(&bottom)),
        BitDepth::Ten => half_rows(depth, top, &bottom),
    }
    if depth != BitDepth::Eight {
        return;
    }
    let source: Vec<_> = source.iter().map(|&x| x as u8).collect();
    let prediction: Vec<_> = prediction.iter().map(|&x| x as u8).collect();
    let backend = crate::test_simd_backend();
    splot_core::with_simd!(backend, simd => hme_cases(
        motion::Grid { simd, backend: Some(backend) }, &source, &prediction,
    ));
}

fn hme_cases<S: fearless_simd::Simd>(kernel: motion::Grid<S>, source: &[u8], prediction: &[u8]) {
    let backend = kernel.backend.expect("bound HME backend");
    let isa = super::super::level_name(kernel.simd.level());
    let implementation = |id, grid_cols| {
        let isa = if grid_cols == Some(8) {
            backend.name()
        } else {
            isa
        };
        let source = match isa {
            "avx2" | "avx512" => KernelSource::NativeSimd(isa),
            "neon" if matches!(grid_cols, Some(2 | 4..)) => KernelSource::NativeSimd(isa),
            _ => KernelSource::generic(isa),
        };
        Implementation::new(id, source).bound(isa)
    };
    let depth = BitDepth::Eight;
    let mut baseline_sads = [[0; 4]; 16];
    motion::sad8x8_x4_scalar((source, 32), (prediction, 35), 4, &mut baseline_sads);
    for (suffix, cols, rows) in [
        ("", 4, 4),
        ("/one_column", 1, 1),
        ("/two_columns", 2, 2),
        ("/overlap", 5, 3),
        ("/odd", 3, 3),
        ("/full", 8, 8),
        ("/wide", 12, 2),
    ] {
        let (stride, pred_stride) = (cols * 8, cols * 8 + 3);
        let (src, pred) = (
            &source[..rows * 8 * stride],
            &prediction[..rows * 8 * pred_stride],
        );
        let blocks = cols * rows;
        let initial = || vec![[u32::MAX; 4]; blocks + 1];
        let case = Workload::new(
            depth,
            &format!("sad8x8_x4{suffix}"),
            "hme-grid-sad",
            format_args!(
                r#""grid":[{cols},{rows}],"blocks_per_call":{blocks},"strides":[{stride},{pred_stride}],"sample_bytes":1,"pixels_per_call":{},"candidates":4,"guard":{},"seeds":[1,7]"#,
                blocks * 64 * 4,
                u32::MAX
            ),
            || {
                fingerprint(
                    src.iter()
                        .chain(pred)
                        .copied()
                        .chain(initial().into_iter().flatten().flat_map(u32::to_le_bytes)),
                )
            },
        );
        let source = (black_box(src), stride);
        let reference = (black_box(pred), pred_stride);
        case.pair(
            implementation("encoder-hme-grid-sad", Some(cols)),
            initial,
            |dst| motion::sad8x8_x4_scalar(source, reference, cols, &mut dst[..blocks]),
            |dst| {
                splot_core::in_scope!(
                    kernel.simd,
                    kernel.sad8x8_x4(source, reference, cols, &mut dst[..blocks])
                );
            },
        );
    }
    let initial = || [[u32::MAX; 4]; 5];
    let sads_bytes = || {
        baseline_sads
            .into_iter()
            .flatten()
            .flat_map(u32::to_le_bytes)
    };
    let case = Workload::new(
        depth,
        "sad_quads",
        "hme-sad-quads",
        format_args!(
            r#""grid":[4,4],"candidates":4,"guard":{},"seeds":[1,7]"#,
            u32::MAX
        ),
        || {
            fingerprint(
                sads_bytes().chain(initial().into_iter().flatten().flat_map(u32::to_le_bytes)),
            )
        },
    );
    case.pair(
        Implementation::new("encoder-hme-sad-quads", KernelSource::generic(isa)).bound(isa),
        initial,
        |dst| motion::sad_quads_scalar(black_box(&baseline_sads), 4, &mut dst[..4]),
        |dst| {
            splot_core::in_scope!(
                kernel.simd,
                kernel.sad_quads(black_box(&baseline_sads), 4, &mut dst[..4])
            );
        },
    );
    for (name, mixed) in [("keep_best", false), ("keep_best/mixed", true)] {
        let mv = [7, -2];
        let begin: [motion::Motion; 16] = std::array::from_fn(|i| {
            if mixed {
                motion::Motion {
                    sad: baseline_sads[i][0]
                        .saturating_add(i as u32 % 3)
                        .saturating_sub(1),
                    mv: [4, -1],
                }
            } else {
                motion::Motion::NONE
            }
        });
        let initial = || [motion::Motion::NONE; 17];
        let restore = |dst: &mut [motion::Motion; 17]| dst[..16].copy_from_slice(black_box(&begin));
        let state_bytes = || {
            begin.into_iter().chain(initial()).flat_map(|m| {
                m.sad
                    .to_le_bytes()
                    .into_iter()
                    .chain(m.mv.into_iter().flat_map(i16::to_le_bytes))
            })
        };
        let case = Workload::new(
            depth,
            name,
            "hme-keep-best",
            format_args!(
                r#""grid":[4,4],"candidate":[7,-2],"mixed_winners":{mixed},"copy_control":"encode/{}/{name}/restore""#,
                depth.bits()
            ),
            || fingerprint(sads_bytes().chain(state_bytes())),
        );
        case.pair(
            implementation("encoder-hme-keep-best", None),
            initial,
            |dst| {
                restore(dst);
                motion::keep_best_scalar(black_box(&baseline_sads), mv, &mut dst[..16]);
            },
            |dst| {
                restore(dst);
                splot_core::in_scope!(
                    kernel.simd,
                    kernel.keep_best(black_box(&baseline_sads), mv, &mut dst[..16])
                );
            },
        );
        case.restore_control(
            "restore-hme-winners",
            &format!(r#""grid":[4,4],"mixed_winners":{mixed}"#),
            || fingerprint(state_bytes()),
            initial,
            restore,
            || std::array::from_fn(|i| begin.get(i).copied().unwrap_or(motion::Motion::NONE)),
        );
    }
}
