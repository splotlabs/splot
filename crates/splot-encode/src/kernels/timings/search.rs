// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::case::{Case, Inputs, baseline_name, require_build_baseline};
use super::kernel_timing::{Fixture, fingerprint, measure_case, selected_case, verify_case};
use super::*;

const MASK_LENGTHS: [usize; 9] = [7, 8, 9, 15, 16, 17, 64, 256, 1024];

fn check_diff_mask(label: &str, src: &[u16], pred: &[u16], shift: u32) {
    let [mut reference, mut actual] = std::array::from_fn(|_| vec![255; src.len() + 1]);
    ScalarKernels.diff_mask(src, pred, shift, &mut reference);
    compound::diff_mask_simd(src, pred, shift, &mut actual);
    for (i, (&value, &want)) in actual.iter().zip(&reference).enumerate() {
        assert_eq!(value, want, "{label}, storage offset {i}");
    }
}

fn time_diff_mask(depth: BitDepth, implementation: &str, src: &[u16], pred: &[u16]) {
    let len = src.len();
    let shift = u32::from(depth.bits()) - 8;
    let label = format!("encode/{}/diff_mask/{len}/{implementation}", depth.bits());
    if !selected_case(&label) {
        return;
    }
    require_build_baseline(&label);
    let mut out = vec![255; len + 1];
    let descriptor = format!(
        r#"{{"version":1,"operation":"encoder-diff-mask","bit_depth":{},"sample_count":{len},
        "input_sample_bytes":2,"output_sample_bytes":1,"offsets":[0,0,0],"units":"samples",
        "pattern":"lcg","seeds":[1,7],"shift":{shift},"guard":255,"cache_mode":"repeated",
        "mutable_state":"overwrite","logical_bytes_per_call":{},"pixels_per_call":{len},"parity":true}}"#,
        depth.bits(),
        len * 5
    )
    .replace('\n', "");
    let workload_id = format!("encode/{}/diff_mask/{len}", depth.bits());
    let fixture = Fixture {
        workload_id: &workload_id,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(
            src.iter()
                .chain(pred)
                .flat_map(|v| v.to_le_bytes())
                .chain(out.iter().copied()),
        ),
        implementation: if implementation == "reference" {
            "scalar-reference"
        } else {
            "encoder-diff-mask"
        },
        requested_policy: "auto",
        resolved_backend: baseline_name(),
        production_dispatch: false,
    };
    if verify_case(&label, &fixture, || {
        check_diff_mask(&label, src, pred, shift);
    }) {
        return;
    }
    if implementation == "reference" {
        measure_case(&label, Some(&fixture), || {
            compound::diff_mask_scalar(black_box(src), black_box(pred), shift, black_box(&mut out));
            black_box(&out);
        });
    } else {
        measure_case(&label, Some(&fixture), || {
            compound::diff_mask_simd(black_box(src), black_box(pred), shift, black_box(&mut out));
            black_box(&out);
        });
    }
}

#[test]
fn diff_mask_matches_reference_at_timing_sizes() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut source = samples(1024, depth, 1);
        let mut prediction = samples(1024, depth, 7);
        let max = (1u16 << depth.bits()) - 1;
        source[..4].copy_from_slice(&[0, max, max, 0]);
        prediction[..4].copy_from_slice(&[max, 0, max, 0]);
        let shift = u32::from(depth.bits()) - 8;
        for len in MASK_LENGTHS {
            let label = format!("{depth:?}, {len} samples");
            check_diff_mask(&label, &source[..len], &prediction[..len], shift);
        }
    }
}

pub(super) fn measure_all(depth: BitDepth) {
    let source = samples(2048, depth, 1);
    let prediction = samples(2048, depth, 7);
    distortion(depth, &source, &prediction);
    compound(depth, &source, &prediction);
    palette(depth, &source, &prediction);
    hash_and_cfl(depth, &source, &prediction);
    cfl_filter_selection(depth);
    rounded_half(depth);
    if depth == BitDepth::Eight {
        hme(depth, &source, &prediction);
    }
}

fn distortion(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let frame = [samples(1984 * 32, depth, 1), samples(1920 * 32, depth, 7)];
    for (shape, w, h, stride, reference_stride, offset) in [
        ("4", 4, 4, 9, 9, 0),
        ("8", 8, 8, 13, 13, 0),
        ("32", 32, 32, 37, 37, 0),
        ("4x16/frame", 4, 16, 1984, 1920, 1),
        ("8x32/frame", 8, 32, 1984, 1920, 1),
    ] {
        let dims = BlockDims::new(w, h).unwrap();
        let pixels = w * h;
        let (source, prediction) = if offset == 0 {
            (source, prediction)
        } else {
            (&frame[0][offset..], &frame[1][offset..])
        };
        let src = &source[..(h - 1) * stride + w];
        let pred = &prediction[..(h - 1) * reference_stride + w];
        let scalar = ScalarKernels;
        let simd = kernels();
        macro_rules! reductions {
            ($($name:ident => $implementation:expr),+ $(,)?) => {$(
                Case::new(
                    depth, &format!("{}/{shape}", stringify!($name)), stringify!($name),
                    format_args!(r#""shape":[{w},{h}],"strides":[{stride},{reference_stride}],"offsets":[{offset},{offset}],"units":"samples","sample_bytes":2,"seeds":[1,7],"blocks_per_call":1,"pixels_per_call":{pixels}"#),
                    || Inputs::default().add(src).add(pred),
                )
                .pair($implementation, || (),
                    |()| scalar.$name(black_box(src), stride, black_box(pred), reference_stride, dims),
                    |()| simd.$name(black_box(src), stride, black_box(pred), reference_stride, dims),
                );
            )+};
        }
        let packed = w == 4 && h == 4;
        reductions!(
            sad => if packed { "encoder-sad-packed4x4" } else { "encoder-sad-rows" },
            sse => if packed { "encoder-sse-packed4x4" } else { "encoder-sse-rows" },
            satd => if w.min(h) == 4 { "encoder-satd-tile4" } else { "encoder-satd-tile8" },
        );
        let guard = i32::MAX;
        let residual = || vec![guard; pixels + 1];
        Case::new(
            depth, &format!("residual/{shape}"), "residual",
            format_args!(r#""shape":[{w},{h}],"strides":[{stride},{reference_stride},{w}],"offsets":[{offset},{offset},0],"units":"samples","sample_bytes":2,"out_sample_bytes":4,"seeds":[1,7],"guard":{guard},"mutable_state":"overwrite","blocks_per_call":1,"pixels_per_call":{pixels}"#),
            || Inputs::default().add(src).add(pred).add(&residual()),
        )
        .pair("encoder-residual", residual,
            |out| scalar.residual(black_box(src), stride, black_box(pred), reference_stride, dims, out),
            |out| simd.residual(black_box(src), stride, black_box(pred), reference_stride, dims, out),
        );
        if offset != 0 {
            continue;
        }
        let pred_stride = stride + 16;
        let counts: &[usize] = if w == 4 { &[16, 5, 6, 7, 8, 9] } else { &[16] };
        for &count in counts {
            let name = if count == 16 {
                format!("sad_row/{shape}")
            } else {
                format!("sad_row/{shape}/{count}-candidates")
            };
            let rounded = count.next_multiple_of(8);
            let pred = &prediction[..(h - 1) * pred_stride + w + rounded - 1];
            let out = || vec![u32::MAX; count + 1];
            let implementation = if w == 4 && count >= 6 {
                "encoder-sad-row-candidates"
            } else {
                "encoder-sad-row-by-block"
            };
            Case::new(
                depth, &name, "sad-row",
                format_args!(r#""shape":[{w},{h}],"strides":[{stride},{pred_stride}],"offsets":[0,0,0],"units":"samples","sample_bytes":2,"seeds":[1,7],"guard":{},"mutable_state":"overwrite","candidate_count":{count},"pixels_per_call":{}"#, u32::MAX, pixels * count),
                || Inputs::default().add(src).add(pred).add(&out()),
            )
            .pair(implementation, out,
                |out| scalar.sad_row(black_box(src), stride, black_box(pred), pred_stride, dims, &mut out[..count]),
                |out| simd.sad_row(black_box(src), stride, black_box(pred), pred_stride, dims, &mut out[..count]),
            );
        }
    }
    for (name, width) in [
        ("sse_row", 256),
        ("sse_row/136", 136),
        ("sse_row/9", 9),
        ("sse_row/15", 15),
        ("sse_row/16", 16),
        ("sse_row/17", 17),
    ] {
        let (a, b) = (&source[..width], &prediction[..width]);
        Case::new(
            depth, name, "sse-row",
            format_args!(r#""sample_count":{width},"sample_bytes":2,"offsets":[0,0],"units":"samples","seeds":[1,7],"pixels_per_call":{width}"#),
            || Inputs::default().add(a).add(b),
        )
        .pair(
            "encoder-sse-row", || (),
            |()| ScalarKernels.sse_row(black_box(a), black_box(b)),
            |()| kernels().sse_row(black_box(a), black_box(b)),
        );
    }
}

fn compound(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let source_row = &source[..256];
    let prediction_row = &prediction[..256];
    let coefficients: Vec<_> = source_row
        .iter()
        .zip(prediction_row)
        .map(|(&s, &p)| i32::from(s) - i32::from(p))
        .collect();
    let reversed: Vec<_> = coefficients.iter().copied().rev().collect();
    let mask: Vec<_> = source_row.iter().map(|x| (x % 65) as u8).collect();
    for len in MASK_LENGTHS {
        for implementation in ["simd", "reference"] {
            time_diff_mask(depth, implementation, &source[..len], &prediction[..len]);
        }
    }
    for len in [256, 60, 7, 8, 9] {
        let stem = |name| {
            if len == 256 {
                String::from(name)
            } else {
                format!("{name}/{len}")
            }
        };
        compound_terms(
            depth,
            &stem("compound_terms"),
            &source_row[..len],
            prediction_row,
            &source[1..257],
            1,
            "seeded",
        );
        let m = &mask[..len];
        let case = Case::new(
            depth,
            &stem("mask_moments"),
            "mask-moments",
            format_args!(
                r#""sample_count":{len},"mask_bytes":1,"coefficient_bytes":4,"offsets":[0,0,0],"units":"samples","pattern":"seeded-residual-and-reverse","seeds":[1,7],"pixels_per_call":{len}"#
            ),
            || Inputs::default().add(m).add(&coefficients).add(&reversed),
        );
        let reference = |(): &mut ()| {
            ScalarKernels.mask_moments(black_box(m), black_box(&coefficients), black_box(&reversed))
        };
        let simd = |(): &mut ()| {
            kernels().mask_moments(black_box(m), black_box(&coefficients), black_box(&reversed))
        };
        case.pair(
            super::super::compound::mask_moments_implementation(),
            || (),
            reference,
            simd,
        );
        case.variant(
            "/generic",
            "encoder-mask-moments-generic",
            || (),
            reference,
            |()| {
                super::super::compound::mask_moments_baseline_generic(
                    black_box(m),
                    black_box(&coefficients),
                    black_box(&reversed),
                )
            },
        );
    }
    let nearby: [u16; 9] = std::array::from_fn(|i| prediction[i].saturating_sub((i % 2) as u16));
    compound_terms(
        depth,
        "compound_terms/9/nearby",
        &source[..9],
        &prediction[..9],
        &nearby,
        0,
        "nearby-predictors",
    );
}

fn compound_terms(
    depth: BitDepth,
    name: &str,
    source: &[u16],
    p0: &[u16],
    p1: &[u16],
    offset: usize,
    pattern: &str,
) {
    let len = source.len();
    let guard = i32::MIN;
    let out = || [vec![guard; 257], vec![guard; 257]];
    Case::new(
        depth, name, "compound-terms",
        format_args!(r#""sample_count":{len},"sample_bytes":2,"output_samples_per_array":257,"offsets":[0,0,{offset}],"units":"samples","pattern":"{pattern}","seeds":[1,7],"guard":{guard},"mutable_state":"overwrite","pixels_per_call":{len}"#),
        || {
            let [de, ee] = out();
            Inputs::default().add(source).add(p0).add(p1).add(&de).add(&ee)
        },
    )
    .pair("encoder-compound-terms", out,
        |[de, ee]| ScalarKernels.compound_terms(black_box(source), (black_box(p0), black_box(p1)), de, ee),
        |[de, ee]| kernels().compound_terms(black_box(source), (black_box(p0), black_box(p1)), de, ee),
    );
}

fn palette(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let four: Vec<_> = source[..64].iter().map(|x| (x % 4) * 63).collect();
    let late: [u16; 60] = std::array::from_fn(|i| {
        if i < 48 {
            (i % 4 * 13) as u16
        } else {
            (64 + i) as u16
        }
    });
    let single = [depth.max_sample() / 2; 15];
    for (name, block, pattern) in [
        ("block_colours/many", &source[..64], "seeded"),
        ("block_colours/many/60", &source[..60], "seeded"),
        ("block_colours/four", &four[..], "four-colours"),
        ("block_colours/four/60", &four[..60], "four-colours"),
        (
            "block_colours/late-limit",
            &late[..],
            "limit-in-final-group",
        ),
        ("block_colours/single/15", &single[..], "single-colour"),
    ] {
        let len = block.len();
        Case::new(
            depth, name, "block-colours",
            format_args!(r#""sample_count":{len},"sample_bytes":2,"offsets":[0],"units":"samples","pattern":"{pattern}","seed":1,"limit":8,"pixels_per_call":{len}"#),
            || Inputs::default().add(block),
        )
        .pair("encoder-block-colours", || (),
            |()| ScalarKernels.block_colours(black_box(block), 8),
            |()| kernels().block_colours(black_box(block), 8),
        );
    }
    for (name, len) in [
        ("nearest_colours", 256),
        ("nearest_colours/17", 17),
        ("nearest_colours/2", 2),
    ] {
        nearest(
            depth,
            name,
            &source[..len],
            &prediction[..8],
            "seeded-unsorted",
            "encoder-palette-distance",
        );
    }
    let max = depth.max_sample();
    nearest(
        depth,
        "nearest_colours/duplicate/17",
        &source[..17],
        &[0, 0, max, max],
        "duplicate-colours",
        "encoder-palette-distance",
    );
    for count in [2, 4, 8] {
        let colors: Vec<_> = (0..count)
            .map(|i| (i as u32 * u32::from(depth.max_sample()) / (count - 1) as u32) as u16)
            .collect();
        for len in [15, 16, 17, 64, 256] {
            nearest(
                depth,
                &format!("nearest_colours/sorted{count}/{len}"),
                &source[..len],
                &colors,
                "sorted-even",
                if count == 2 {
                    "encoder-palette-midpoint"
                } else {
                    "encoder-palette-midpoints"
                },
            );
        }
    }
}

fn nearest(
    depth: BitDepth,
    name: &str,
    samples: &[u16],
    colors: &[u16],
    pattern: &str,
    implementation: &str,
) {
    let (len, colors_count) = (samples.len(), colors.len());
    let out = || vec![255; len + 1];
    Case::new(
        depth, name, "nearest-colours",
        format_args!(r#""sample_count":{len},"palette_count":{colors_count},"sample_bytes":2,"output_sample_bytes":1,"offsets":[0,0,0],"units":"samples","palette_pattern":"{pattern}","seeds":[1,7],"guard":255,"mutable_state":"overwrite","pixels_per_call":{len}"#),
        || Inputs::default().add(samples).add(colors).add(&out()),
    )
    .pair(implementation, out,
        |out| ScalarKernels.nearest_colours(black_box(samples), black_box(colors), out),
        |out| kernels().nearest_colours(black_box(samples), black_box(colors), out),
    );
}

fn hash_and_cfl(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let rows: Vec<_> = source.iter().map(|&x| u32::from(x)).collect();
    for columns in [256, 57, 5, 7, 8, 9] {
        let stem = |name| {
            if columns == 256 {
                String::from(name)
            } else {
                format!("{name}/{columns}")
            }
        };
        row_hash(
            depth,
            &stem("row_hashes"),
            &source[..columns + 7],
            columns,
            0,
        );
        if columns == 9 {
            row_hash(
                depth,
                "row_hashes/9/offset-padded",
                &source[1..33],
                columns,
                1,
            );
        }
        let hash_rows = std::array::from_fn(|i| &rows[i * columns..][..columns]);
        column_hash(
            depth,
            &stem("column_hashes"),
            hash_rows,
            columns,
            "seeded-widened",
        );
        if columns == 9 {
            let hash_rows: [Vec<u32>; 8] = std::array::from_fn(|i| {
                let mut out = vec![0; columns];
                ScalarKernels.row_hashes(&source[i * 16..][..columns + 7], &mut out);
                out
            });
            column_hash(
                depth,
                "column_hashes/9/row-hash-input",
                hash_rows.each_ref().map(Vec::as_slice),
                columns,
                "row-hash-output",
            );
        }
    }
    let all = [[1, 2, 1]; 3];
    let filter_420 = crate::encoder_syntax::CFL_FILTERS_420[1];
    let filter_422 = [[0; 3], crate::encoder_syntax::CFL_FILTERS_422[1], [0; 3]];
    for (name, width, filter, weights, replicated) in [
        ("cfl_downsample", 128, "synthetic", &all, false),
        ("cfl_downsample/31", 31, "420-filter1", &filter_420, false),
        ("cfl_downsample/4", 4, "420-filter1", &filter_420, false),
        ("cfl_downsample/420/7", 7, "420-filter1", &filter_420, false),
        ("cfl_downsample/420/8", 8, "420-filter1", &filter_420, false),
        ("cfl_downsample/420/9", 9, "420-filter1", &filter_420, false),
        ("cfl_downsample/422/9", 9, "422-filter1", &filter_422, false),
        (
            "cfl_downsample/420/9/replicated-top",
            9,
            "420-filter1",
            &filter_420,
            true,
        ),
    ] {
        let luma_width = 2 * width;
        let luma = [
            &source[..luma_width],
            if replicated {
                &source[..luma_width]
            } else {
                &prediction[..luma_width]
            },
            &source[1..=luma_width],
        ];
        let out = || vec![i32::MIN; width + 1];
        let inputs = || {
            luma.into_iter()
                .fold(Inputs::default(), Inputs::add)
                .add(weights.as_flattened())
                .add(&out())
        };
        Case::new(
            depth, name, "cfl-downsample",
            format_args!(r#""luma_shape":[{luma_width},3],"chroma_samples":{width},"filter":"{filter}","replicated_top":{replicated},"sample_bytes":2,"output_sample_bytes":4,"offsets":[0,0,1,0],"units":"samples","seeds":[1,7],"guard":{},"mutable_state":"overwrite","pixels_per_call":{width}"#, i32::MIN),
            inputs,
        )
        .pair("encoder-cfl-downsample", out,
            |out| ScalarKernels.cfl_downsample(weights, black_box(luma), &mut out[..width]),
            |out| kernels().cfl_downsample(weights, black_box(luma), &mut out[..width]),
        );
    }
}

fn cfl_filter_selection(depth: BitDepth) {
    for (chroma, sampling) in [
        (crate::PixelFormat::Yuv420, "420"),
        (crate::PixelFormat::Yuv422, "422"),
    ] {
        let name = format!("cfl_filter_selection/{sampling}");
        if !selected_case(&format!("encode/{}/{name}", depth.bits())) {
            continue;
        }
        let expected = 1;
        let frame = crate::cfl_filter::sited_frame(chroma, expected, depth);
        let [_, chroma_size, _] = frame.plane_sizes() else {
            unreachable!("The fixture uses three planes");
        };
        Case::new(
            depth, &name, "cfl-filter-selection",
            format_args!(r#""luma_shape":[64,48],"chroma_shape":[{},{}],"chroma_sampling":"{sampling}","sample_bytes":2,"pattern":"sited-filter-1","shared_filter_tables":"splot_decode","entry":"cfl_ds_filter","includes_scratch_allocation":true"#, chroma_size.width(), chroma_size.height()),
            || frame.planes().iter().map(Vec::as_slice).fold(Inputs::default(), Inputs::add),
        )
        .variant("", "encoder-cfl-filter-selection", || (),
            |()| expected as u8,
            |()| crate::cfl_filter::cfl_ds_filter(black_box(&frame)),
        );
    }
}

fn row_hash(depth: BitDepth, name: &str, row: &[u16], columns: usize, offset: usize) {
    let out = || vec![u32::MAX; columns + 1];
    Case::new(
        depth, name, "row-hashes",
        format_args!(r#""column_count":{columns},"input_samples":{},"sample_bytes":2,"out_sample_bytes":4,"offsets":[{offset},0],"units":"samples","seed":1,"guard":{},"mutable_state":"overwrite""#, row.len(), u32::MAX),
        || Inputs::default().add(row).add(&out()),
    )
    .pair("encoder-row-hashes", out,
        |out| ScalarKernels.row_hashes(black_box(row), &mut out[..columns]),
        |out| kernels().row_hashes(black_box(row), &mut out[..columns]),
    );
}

fn column_hash(depth: BitDepth, name: &str, rows: [&[u32]; 8], columns: usize, pattern: &str) {
    let out = || vec![u32::MAX; columns + 1];
    let inputs = || {
        rows.into_iter()
            .fold(Inputs::default(), Inputs::add)
            .add(&out())
    };
    Case::new(
        depth, name, "column-hashes",
        format_args!(r#""shape":[{columns},8],"word_bytes":4,"offsets":[0,0],"units":"samples","pattern":"{pattern}","seed":1,"guard":{},"mutable_state":"overwrite""#, u32::MAX),
        inputs,
    )
    .pair("encoder-column-hashes", out,
        |out| ScalarKernels.column_hashes(black_box(rows), out),
        |out| kernels().column_hashes(black_box(rows), out),
    );
}

fn rounded_half(depth: BitDepth) {
    let src = samples(1985, depth, 1);
    let pred = samples(1985, depth, 17);
    for (name, len) in [
        ("rounded_half_row", 256usize),
        ("rounded_half_row/15", 15),
        ("rounded_half_row/16", 16),
        ("rounded_half_row/17", 17),
        ("rounded_half_row/1985", 1985),
    ] {
        let (src, pred) = (&src[..len], &pred[..len]);
        let count = len.div_ceil(2);
        let out = || vec![u16::MAX; count + 1];
        Case::new(
            depth, name, "rounded-half-row",
            format_args!(r#""input_samples_per_row":{len},"output_samples":{count},"sample_bytes":2,"offsets":[0,0,0],"units":"samples","seeds":[1,17],"guard":{},"mutable_state":"overwrite","pixels_per_call":{count}"#, u16::MAX),
            || Inputs::default().add(src).add(pred).add(&out()),
        )
        .variant("", "encoder-rounded-half-row", out,
            |out| {
                for (value, (a, b)) in out.iter_mut().zip(src.chunks(2).zip(pred.chunks(2))) {
                    *value = (a[0] + a[a.len() - 1] + b[0] + b[b.len() - 1] + 2) / 4;
                }
            },
            |out| motion::rounded_half_row(black_box(src), black_box(pred), &mut out[..count]),
        );
    }
}

fn hme(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let src: Vec<_> = source.iter().map(|&x| x as u8).collect();
    let pred: Vec<_> = prediction.iter().map(|&x| x as u8).collect();
    for (name, cols, rows, stride, reference_stride) in [
        ("sad8x8_x4", 4, 4, 32, 35),
        ("sad8x8_x4/one_column", 1, 1, 8, 11),
        ("sad8x8_x4/odd-grid", 3, 4, 29, 33),
        ("sad8x8_x4/superblock", 8, 8, 64, 67),
    ] {
        let src_storage = samples(stride * rows * 8, depth, 1);
        let pred_storage = samples(reference_stride * rows * 8, depth, 7);
        let source: Vec<_> = src_storage.into_iter().map(|x| x as u8).collect();
        let prediction: Vec<_> = pred_storage.into_iter().map(|x| x as u8).collect();
        let blocks = cols * rows;
        let pixels = blocks * 64 * 4;
        let out = || vec![[u32::MAX; 4]; blocks + 1];
        let case = Case::new(
            depth,
            name,
            "sad8x8-x4",
            format_args!(
                r#""grid":[{cols},{rows}],"block_shape":[8,8],"strides":[{stride},{reference_stride}],"candidate_count":4,"sample_bytes":1,"offsets":[0,0,0],"units":"samples","seeds":[1,7],"guard":{},"mutable_state":"overwrite","blocks_per_call":{blocks},"pixels_per_call":{pixels}"#,
                u32::MAX
            ),
            || {
                Inputs::default()
                    .add(&source)
                    .add(&prediction)
                    .add(out().as_flattened())
            },
        );
        let implementation = if cols == 1 {
            "encoder-hme-single-sad"
        } else if cols % 2 == 0 {
            "encoder-hme-paired-sad"
        } else {
            "encoder-hme-paired-and-single-sad"
        };
        case.pair(
            implementation,
            out,
            |out| {
                ScalarKernels.sad8x8_x4(
                    (black_box(&source), stride),
                    (black_box(&prediction), reference_stride),
                    cols,
                    &mut out[..blocks],
                );
            },
            |out| {
                kernels().sad8x8_x4(
                    (black_box(&source), stride),
                    (black_box(&prediction), reference_stride),
                    cols,
                    &mut out[..blocks],
                );
            },
        );
    }
    let mut sads = [[0; 4]; 16];
    ScalarKernels.sad8x8_x4((&src, 32), (&pred, 35), 4, &mut sads);
    let quads = || [[u32::MAX; 4]; 5];
    Case::new(
        depth, "sad_quads", "sad-quads",
        format_args!(r#""grid":[4,4],"output_grid":[2,2],"candidate_count":4,"seeds":[1,7],"guard":{},"mutable_state":"overwrite""#, u32::MAX),
        || Inputs::default().add(sads.as_flattened()).add(quads().as_flattened()),
    )
    .pair("encoder-sad-quads", quads,
        |out| ScalarKernels.sad_quads(black_box(&sads), 4, &mut out[..4]),
        |out| kernels().sad_quads(black_box(&sads), 4, &mut out[..4]),
    );
    best_motion(depth, &sads, false);
    best_motion(depth, &sads, true);

    for (name, len) in [
        ("downscale_row", 256),
        ("downscale_row/100", 100),
        ("downscale_row/9", 9),
        ("downscale_row/15", 15),
        ("downscale_row/16", 16),
        ("downscale_row/17", 17),
    ] {
        let (a, b) = (&src[..2 * len], &pred[..2 * len]);
        let out = || vec![255; len + 1];
        Case::new(
            depth, name, "downscale-row",
            format_args!(r#""input_samples_per_row":{},"output_samples":{len},"sample_bytes":1,"offsets":[0,0,0],"units":"samples","seeds":[1,7],"guard":255,"mutable_state":"overwrite","pixels_per_call":{len}"#, 2 * len),
            || Inputs::default().add(a).add(b).add(&out()),
        )
        .pair("encoder-downscale-row", out,
            |out| ScalarKernels.downscale_row(black_box(a), black_box(b), &mut out[..len]),
            |out| kernels().downscale_row(black_box(a), black_box(b), &mut out[..len]),
        );
    }
}

fn best_motion(depth: BitDepth, sads: &[[u32; 4]; 16], mixed: bool) {
    let name = if mixed {
        "keep_best/mixed"
    } else {
        "keep_best"
    };
    let guard = motion::Motion {
        sad: 11,
        mv: [19, -13],
    };
    let initial = || [guard; 17];
    let prior = std::array::from_fn::<_, 16, _>(|i| {
        if mixed && i % 3 != 0 {
            let min = *sads[i].iter().min().unwrap();
            motion::Motion {
                sad: min.saturating_sub((i % 3 - 1) as u32),
                mv: [9, 6],
            }
        } else {
            motion::Motion::NONE
        }
    });
    let reset = |out: &mut [motion::Motion; 17]| out[..16].copy_from_slice(black_box(&prior));
    let state = |values: &[motion::Motion], inputs| {
        values.iter().fold(inputs, |inputs: Inputs, value| {
            inputs.add(&[value.sad]).add(&value.mv)
        })
    };
    let pattern = if mixed {
        "mixed-new-equal-retained"
    } else {
        "no-prior-winner"
    };
    Case::new(
        depth, name, "keep-best",
        format_args!(r#""blocks_per_call":16,"candidate_count":4,"motion":[7,-2],"seeds":[1,7],"pattern":"{pattern}","mutable_state":"restore-prior-winners","copy_control":"encode/{}/{name}/restore""#, depth.bits()),
        || state(&prior, state(&initial(), Inputs::default().add(sads.as_flattened()))),
    )
    .pair("encoder-keep-best", initial,
        |out| { reset(out); ScalarKernels.keep_best(black_box(sads), [7, -2], &mut out[..16]); },
        |out| { reset(out); kernels().keep_best(black_box(sads), [7, -2], &mut out[..16]); },
    );
    Case::new(
        depth,
        &format!("{name}/restore"),
        "restore-motion",
        format_args!(r#""blocks_per_call":16,"pattern":"{pattern}","mutable_state":"copy-only""#),
        || state(&prior, state(&initial(), Inputs::default())),
    )
    .variant(
        "",
        "copy-only",
        initial,
        |out| {
            for (target, &value) in out.iter_mut().zip(&prior) {
                *target = value;
            }
        },
        reset,
    );
}
