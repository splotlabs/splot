// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{colours, motion, samples};
use super::*;

pub(super) fn register(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    compound_terms(depth, source, prediction);
    palette(depth, source, prediction);
    hashes(depth, source);
    cfl(depth, source, prediction);
    cfl_selection(depth);
    motion_cases(depth, source, prediction);
}

fn compound_terms(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let close: [u16; 9] = std::array::from_fn(|i| prediction[i].saturating_sub((i % 2) as u16));
    for (suffix, n, p1) in [
        ("", 256, &source[1..257]),
        ("/60", 60, &source[1..61]),
        ("/7", 7, &source[1..8]),
        ("/8", 8, &source[1..9]),
        ("/9", 9, &source[1..10]),
        ("/9/nearby", 9, &close[..]),
    ] {
        let (s, p0) = (&source[..n], &prediction[..n]);
        let initial = || std::array::from_fn(|_| vec![i32::MAX; n + 1]);
        let case = Workload::new(
            depth,
            &format!("compound_terms{suffix}"),
            "compound-terms",
            format_args!(
                r#""samples":{n},"sample_bytes":2,"output_sample_bytes":4,"guard":{},"pixels_per_call":{n},"input_pattern":"{suffix}""#,
                i32::MAX
            ),
            || {
                fingerprint(
                    s.iter()
                        .chain(p0)
                        .chain(p1)
                        .flat_map(|x| x.to_le_bytes())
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
                    black_box(s),
                    (black_box(p0), black_box(p1)),
                    &mut de[..n],
                    &mut ee[..n],
                )
            }
        );
    }
}

fn palette(depth: BitDepth, source: &[u16], prediction: &[u16]) {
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
        let n = values.len();
        let case = Workload::new(
            depth,
            &format!("block_colours/{name}"),
            "block-colours",
            format_args!(
                r#""samples":{n},"sample_bytes":2,"limit":8,"pixels_per_call":{n},"pattern":"{name}""#
            ),
            || fingerprint(values.iter().flat_map(|x| x.to_le_bytes())),
        );
        pair!(case, "encoder-block-colours", || (), |kernel, ()| kernel
            .block_colours(black_box(values), 8));
    }
    let max = depth.max_sample();
    nearest(depth, "", &source[..256], &prediction[..8]);
    nearest(depth, "/17", &source[..17], &prediction[..8]);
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

fn nearest(depth: BitDepth, suffix: &str, values: &[u16], palette: &[u16]) {
    use colours::PaletteMidpoints;

    let n = values.len();
    let initial = || vec![u8::MAX; n + 1];
    let case = Workload::new(
        depth,
        &format!("nearest_colours{suffix}"),
        "nearest-colours",
        format_args!(
            r#""samples":{n},"colours":{},"sample_bytes":2,"output_sample_bytes":1,"pixels_per_call":{n},"guard":255"#,
            palette.len()
        ),
        || {
            fingerprint(
                values
                    .iter()
                    .chain(palette)
                    .flat_map(|x| x.to_le_bytes())
                    .chain(initial()),
            )
        },
    );
    let mids = colours::palette_midpoints(palette);
    let id = match mids {
        Some(PaletteMidpoints::Pair(_)) => "encoder-palette-midpoint",
        Some(PaletteMidpoints::Sorted { .. }) => "encoder-palette-midpoints",
        None => "encoder-palette-distance",
    };
    let entry = if colours::use_palette_midpoints(n) {
        id
    } else {
        "encoder-palette-distance"
    };
    pair!(
        case,
        Implementation::from(entry).production(),
        initial,
        |kernel, dst| {
            kernel.nearest_colours(black_box(values), black_box(palette), &mut dst[..n]);
        }
    );
    if let Some(mids) = mids {
        let scalar =
            |dst: &mut Vec<u8>| ScalarKernels.nearest_colours(values, palette, &mut dst[..n]);
        dispatch!(Level::baseline(), token => {
            match mids {
                PaletteMidpoints::Pair(mid) => case.variant("midpoints", Implementation::from(id).bound(build_backend()), initial,
                    |dst| colours::map_sorted_palette(token, black_box(values), &mut dst[..n], black_box([mid])), scalar),
                PaletteMidpoints::Sorted { mids, count } => case.variant("midpoints", Implementation::from(id).bound(build_backend()), initial,
                    |dst| colours::map_sorted_palette(token, black_box(values), &mut dst[..n], black_box(&mids[..count])), scalar),
            }
            case.variant("distance", Implementation::from("encoder-palette-distance").bound(build_backend()), initial,
                |dst| colours::nearest_distances(token, black_box(values), black_box(palette[0]), black_box(&palette[1..]), &mut dst[..n]), scalar);
        });
    }
}

fn hashes(depth: BitDepth, source: &[u16]) {
    let hash_words: Vec<_> = source.iter().copied().map(u32::from).collect();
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
                r#""columns":{n},"input_samples":{},"sample_bytes":2,"output_sample_bytes":4,"offset":{offset},"guard":{}"#,
                row.len(),
                u32::MAX
            ),
            || {
                fingerprint(
                    row.iter()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(initial().into_iter().flat_map(u32::to_le_bytes)),
                )
            },
        );
        pair!(row_case, "encoder-row-hashes", initial, |kernel, dst| {
            kernel.row_hashes(black_box(row), &mut dst[..n]);
        });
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
        pair!(column, "encoder-column-hashes", initial, |kernel, dst| {
            kernel.column_hashes(black_box(rows), &mut dst[..n]);
        });
    }
}

fn cfl(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    use crate::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};

    let all = [[1, 2, 1]; 3];
    let filter422 = [[0; 3], CFL_FILTERS_422[1], [0; 3]];
    for (suffix, n, filters, kind, edge) in [
        ("", 128, &all, "synthetic", false),
        ("/31", 31, &CFL_FILTERS_420[1], "420-1", false),
        ("/4", 4, &CFL_FILTERS_420[1], "420-1", false),
        ("/420/7", 7, &CFL_FILTERS_420[1], "420-1", false),
        ("/420/8", 8, &CFL_FILTERS_420[1], "420-1", false),
        ("/420/9", 9, &CFL_FILTERS_420[1], "420-1", false),
        ("/422/9", 9, &filter422, "422-1", false),
        (
            "/420/9/replicated-top",
            9,
            &CFL_FILTERS_420[1],
            "420-1",
            true,
        ),
    ] {
        let (a, b, c) = (&source[..2 * n], &prediction[..2 * n], &source[1..=2 * n]);
        let rows = [a, if edge { a } else { b }, c];
        let initial = || vec![i32::MAX; n + 1];
        let case = Workload::new(
            depth,
            &format!("cfl_downsample{suffix}"),
            "cfl-downsample",
            format_args!(
                r#""chroma_samples":{n},"sample_bytes":2,"output_sample_bytes":4,"filter":"{kind}","replicated_top":{edge},"pixels_per_call":{n},"guard":{}"#,
                i32::MAX
            ),
            || {
                fingerprint(
                    rows.into_iter()
                        .flatten()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(
                            filters
                                .as_flattened()
                                .iter()
                                .copied()
                                .chain(initial())
                                .flat_map(i32::to_le_bytes),
                        ),
                )
            },
        );
        pair!(case, "encoder-cfl-downsample", initial, |kernel, dst| {
            kernel.cfl_downsample(filters, black_box(rows), &mut dst[..n]);
        });
    }
}

fn cfl_selection(depth: BitDepth) {
    for (chroma, name) in [
        (crate::PixelFormat::Yuv420, "420"),
        (crate::PixelFormat::Yuv422, "422"),
    ] {
        let selector = format!("cfl_filter_selection/{name}");
        let frame = crate::cfl_filter::sited_frame(chroma, 1, depth);
        let case = Workload::new(
            depth,
            &selector,
            "cfl-filter-selection",
            format_args!(
                r#""luma_shape":[64,48],"chroma":"{name}","sample_bytes":2,"pattern":"sited-filter-1","tables":"shared-decoder","includes_scratch_allocation":true"#
            ),
            || {
                fingerprint(
                    frame
                        .planes()
                        .iter()
                        .flatten()
                        .flat_map(|x| x.to_le_bytes()),
                )
            },
        );
        case.variant(
            "",
            Implementation::new("encoder-cfl-filter-selection", KernelSource::Composite),
            || (),
            |()| crate::cfl_filter::cfl_ds_filter(black_box(&frame)),
            |()| 1,
        );
    }
}

fn motion_cases(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let top = &source[..256];
    let bottom = samples(256, depth, 17);
    for (suffix, n) in [("", 256usize), ("/15", 15), ("/16", 16), ("/17", 17)] {
        let count = n.div_ceil(2);
        let (a, b) = (&top[..n], &bottom[..n]);
        let initial = || vec![u16::MAX; count + 1];
        let case = Workload::new(
            depth,
            &format!("rounded_half_row{suffix}"),
            "rounded-half-row",
            format_args!(
                r#""input_width":{n},"output_width":{count},"sample_bytes":2,"pixels_per_call":{count},"edge":"repeat-last","guard":{},"seeds":[1,17]"#,
                u16::MAX
            ),
            || {
                fingerprint(
                    a.iter()
                        .chain(b)
                        .copied()
                        .chain(initial())
                        .flat_map(u16::to_le_bytes),
                )
            },
        );
        case.variant(
            "",
            "encoder-rounded-half-row",
            initial,
            |dst| {
                motion::rounded_half_row(black_box(a), black_box(b), &mut dst[..count]);
            },
            |dst| {
                for (dst, (a, b)) in dst.iter_mut().zip(a.chunks(2).zip(b.chunks(2))) {
                    *dst = (a[0] + a[a.len() - 1] + b[0] + b[b.len() - 1] + 2) / 4;
                }
            },
        );
    }
    if depth != BitDepth::Eight {
        return;
    }
    let source: Vec<_> = source.iter().map(|&x| x as u8).collect();
    let prediction: Vec<_> = prediction.iter().map(|&x| x as u8).collect();
    let mut baseline_sads = [[0; 4]; 16];
    ScalarKernels.sad8x8_x4((&source, 32), (&prediction, 35), 4, &mut baseline_sads);
    for (suffix, cols, rows) in [
        ("", 4, 4),
        ("/one_column", 1, 1),
        ("/odd", 3, 3),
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
        pair!(case, "encoder-hme-grid-sad", initial, |kernel, dst| {
            kernel.sad8x8_x4(
                (black_box(src), stride),
                (black_box(pred), pred_stride),
                cols,
                &mut dst[..blocks],
            );
        });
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
    pair!(case, "encoder-hme-sad-quads", initial, |kernel, dst| {
        kernel.sad_quads(black_box(&baseline_sads), 4, &mut dst[..4]);
    });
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
        pair!(case, "encoder-hme-keep-best", initial, |kernel, dst| {
            restore(dst);
            kernel.keep_best(black_box(&baseline_sads), mv, &mut dst[..16]);
        });
        let control = Workload::new(
            depth,
            &format!("{name}/restore"),
            "restore-hme-winners",
            format_args!(r#""grid":[4,4],"mixed_winners":{mixed},"mutable_state":"copy-only""#),
            || fingerprint(state_bytes()),
        );
        control.variant(
            "",
            Implementation::new("copy-only", KernelSource::Control),
            initial,
            restore,
            |dst| {
                for (dst, value) in dst.iter_mut().zip(begin) {
                    *dst = value;
                }
            },
        );
    }
    for (suffix, n) in [
        ("", 256),
        ("/100", 100),
        ("/9", 9),
        ("/15", 15),
        ("/16", 16),
        ("/17", 17),
    ] {
        let (a, b) = (&source[..2 * n], &prediction[..2 * n]);
        let initial = || vec![u8::MAX; n + 1];
        let case = Workload::new(
            depth,
            &format!("downscale_row{suffix}"),
            "hme-downscale-row",
            format_args!(
                r#""output_width":{n},"sample_bytes":1,"pixels_per_call":{n},"guard":255,"seeds":[1,7]"#
            ),
            || fingerprint(a.iter().chain(b).copied().chain(initial())),
        );
        pair!(case, "encoder-hme-downscale", initial, |kernel, dst| kernel
            .downscale_row(black_box(a), black_box(b), &mut dst[..n]));
    }
}
