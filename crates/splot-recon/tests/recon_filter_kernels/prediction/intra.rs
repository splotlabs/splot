// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::directional::{check_derivatives, tables::DR_INTRA_DERIVATIVE};
use super::*;
use crate::{black_box, restore_samples};

#[path = "../../../src/intra_dip_oracle.rs"]
mod dip_oracle;

#[path = "../../../src/intra_smooth_oracle.rs"]
mod smooth_oracle;

fn paeth<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    stride: usize,
    left: &[T],
    above: &[T],
    corner: T,
) {
    let kernels = KernelSelection::of(bench.host);
    let route = if size.width() >= 32 && kernels != KernelSelection::default() {
        format!("paeth.{}.wide-table.avx512", T::TYPE_NAME)
    } else {
        bench.generic(&format!("paeth.{}", T::TYPE_NAME))
    };
    bench.case("paeth", size).block(
        &route,
        stride,
        r#""paeth-edges""#,
        words(left).chain(words(above)).chain(words(&[corner])),
        |out| {
            predict_intra_paeth_rect_into_with(
                bench.host.backend(),
                kernels,
                bench.depth,
                size,
                IntraPaethEdges::new(left, above, corner),
                out,
                stride,
            )
            .unwrap();
        },
        || {
            let prediction = raster(size.width(), size.height(), |x, y| {
                let left = i32::from(left[y].to_u16());
                let above = i32::from(above[x].to_u16());
                let corner = i32::from(corner.to_u16());
                let target = left + above - corner;
                [left, above, corner]
                    .into_iter()
                    .min_by_key(|sample| (target - sample).abs())
                    .unwrap() as u16
            });
            (prediction, ())
        },
    );
}

fn palette<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let kernels = KernelSelection::of(bench.host);
    let colors = std::array::from_fn(|i| input[i].to_u16());
    let map: Vec<_> = words(&input[..size.sample_count()])
        .map(|x| (x & 7) as u8)
        .collect();
    let route = if map.len().is_multiple_of(64) && kernels != KernelSelection::default() {
        format!("palette.{}.wide-table.avx512", T::TYPE_NAME)
    } else {
        bench.generic(&format!("palette.{}", T::TYPE_NAME))
    };
    bench.case("palette", size).block(
        &route,
        size.width(),
        r#""colors-and-indices""#,
        colors
            .into_iter()
            .map(i32::from)
            .chain(map.iter().copied().map(i32::from)),
        |out: &mut [T]| {
            predict_intra_palette_into_with(bench.host.backend(), kernels, &colors, &map, out)
                .unwrap()
        },
        || {
            (
                map.iter().map(|&i| colors[usize::from(i)]).collect(),
                *map.iter().max().unwrap(),
            )
        },
    );
}

pub(super) fn smooth_route<T: ReconSample>(bench: Bench) -> String {
    if T::MAX_VALUE == 255 && bench.avx2() {
        "smooth.u8.avx2".to_string()
    } else {
        bench.generic("smooth")
    }
}

pub(super) fn smooth_reference<T: ReconSample>(
    depth: BitDepth,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    left: &[T],
    above: &[T],
) -> Vec<u16> {
    let edges = IntraSmoothEdges::new(left, above);
    raster(size.width(), size.height(), |x, y| {
        smooth_oracle::predict_smooth_sample(depth, size, mode, edges, y, x)
            .unwrap()
            .to_u16()
    })
}

pub(super) fn dc_reference<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    left: Option<&[T]>,
    above: Option<&[T]>,
    ibp: bool,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let count = left.map_or(0, <[T]>::len) + above.map_or(0, <[T]>::len);
    let sum: i32 = left.into_iter().chain(above).flat_map(words).sum();
    let dc = (sum as usize + count / 2)
        .checked_div(count)
        .map_or(1 << (bench.depth.bits() - 1), |value| value as u16);
    let blend = |sample, position, len| {
        let weights: &[u16] = match len {
            8 => &[86, 107],
            16 => &[77, 90, 102, 115],
            _ => unreachable!(),
        };
        let weight = u32::from(weights[position]);
        ((u32::from(dc) * weight + u32::from(sample) * (128 - weight) + 64) / 128) as u16
    };
    raster(w, h, |x, y| {
        if ibp {
            if let Some(above) = above
                && y < h / 4
                && (w >= h || left.is_none() || x >= w / 4)
            {
                return blend(above[x].to_u16(), y, h);
            }
            if let Some(left) = left
                && x < w / 4
                && (w < h || above.is_none() || y >= h / 4)
            {
                return blend(left[y].to_u16(), x, w);
            }
        }
        dc
    })
}

fn smooth<T: ReconSample>(
    bench: Bench,
    name: &str,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    edges: [&[T]; 2],
) {
    let [left, above] = edges;
    let w = size.width();
    bench.case(name, size).block(
        &smooth_route::<T>(bench),
        w,
        &format!(r#""{mode:?}""#),
        words(left).chain(words(above)),
        |out| {
            predict_intra_smooth_rect_into_with(
                bench.host.backend(),
                bench.depth,
                size,
                mode,
                IntraSmoothEdges::new(left, above),
                out,
                w,
            )
            .unwrap();
        },
        || (smooth_reference(bench.depth, size, mode, left, above), ()),
    );
}

fn dip<T: ReconSample>(
    bench: Bench,
    name: &str,
    size: IntraRectBlockSize,
    (mode, transpose): (usize, bool),
    edges: [&[T]; 2],
    corner: T,
) {
    let [left, above] = edges;
    let (w, h) = (size.width(), size.height());
    bench.case(name, size).block(
        &bench.generic("dip"),
        w,
        &format!(r#"{{"mode":{mode},"transpose":{transpose}}}"#),
        words(left).chain(words(above)).chain(words(&[corner])),
        |out| {
            predict_intra_dip_rect_into_with(
                bench.host.backend(),
                bench.depth,
                size,
                mode,
                transpose,
                IntraDipEdges::new(left, above, corner),
                out,
                w,
            )
            .unwrap();
        },
        || {
            let left: Vec<_> = words(left).map(|v| v as u16).collect();
            let above: Vec<_> = words(above).map(|v| v as u16).collect();
            // AV2 § 9.8 Dip_Weights, serialized as little-endian i32 values.
            let weights = splot_tables::tables::loop_restoration::DIP_WEIGHTS
                .iter()
                .flatten()
                .flatten()
                .flat_map(|&weight| weight.to_le_bytes());
            assert_eq!(fingerprint(weights), 0x186c_8744_778d_b9ad);
            let prediction = dip_oracle::spec_dip(
                (w, h, i32::from(bench.depth.max_sample())),
                (mode, transpose),
                &left,
                &above,
                corner.to_u16(),
            );
            (prediction.into_iter().map(|v| v as u16).collect(), ())
        },
    );
}

fn angular_blend<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    name: &str,
    angle: u16,
    input: &[T],
) {
    let (w, h) = (size.width(), size.height());
    let primary = &input[7..7 + w * h];
    let secondary = &input[..w * h];
    bench.case(name, size).block(
        &bench.generic("ibp-angular"),
        w,
        &format!(r#"{{"angle":{angle},"reset":"copy-primary"}}"#),
        words(primary).chain(words(secondary)),
        |out| {
            restore_samples(out, primary);
            apply_ibp_dr_blend_rect_with(bench.host.backend(), size, angle, out, secondary)
                .unwrap();
        },
        || {
            check_derivatives();
            let values = raster(w, h, |x, y| {
                let (row, column, index) = if angle < 90 {
                    (y, x, 90 - angle)
                } else {
                    (x, y, angle - 180)
                };
                let distance =
                    (column as u64 + 1) * u64::from(DR_INTRA_DERIVATIVE[usize::from(index)]);
                let divisor = (row as u64 + 1) * 64 + distance;
                let exponent = divisor.ilog2();
                let mantissa = ((divisor * 128 + (1 << (exponent - 1))) >> exponent).min(256);
                let scale = (65_536 + mantissa / 2) / mantissa;
                let shift = exponent + 2;
                let weight = ((distance * scale + (1 << (shift - 1))) >> shift) as u32;
                let [first, second] =
                    [primary, secondary].map(|src| u32::from(src[y * w + x].to_u16()));
                ((first * weight + second * (128 - weight) + 64) / 128) as u16
            });
            (values, ())
        },
    );
}

pub(super) fn blocks<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let backend = bench.host.backend();
    let w = size.width();
    let n = size.sample_count();
    let (left, above) = (&input[..w], &input[w..2 * w]);
    paeth(bench, size, w, left, above, input[0]);
    palette(bench, size, input);
    smooth(
        bench,
        "smooth",
        size,
        IntraSmoothMode::Smooth,
        [&input[..=w], &input[w..=2 * w]],
    );
    bench.case("ibp_dc", size).block(
        &bench.generic("ibp-dc"),
        w,
        r#""both-edges""#,
        words(left).chain(words(above)),
        |out| {
            predict_intra_ibp_dc_rect_into_with(
                backend,
                bench.depth,
                size,
                IntraDcEdges::both(left, above),
                out,
                w,
            )
            .unwrap();
        },
        || (dc_reference(bench, size, Some(left), Some(above), true), ()),
    );
    angular_blend(bench, size, "ibp_dr", 45, input);
    dip(bench, "dip", size, (0, false), [left, above], input[0]);

    let (primary, secondary) = (&input[7..7 + n], &input[..n]);
    bench.case("average", size).block(
        &bench.generic("average"),
        w,
        r#""copy-primary""#,
        words(primary).chain(words(secondary)),
        |out| {
            restore_samples(out, primary);
            average_intra_predictions_with(backend, out, secondary).unwrap();
        },
        || {
            (
                words(primary)
                    .zip(words(secondary))
                    .map(|(a, b)| ((a + b + 1) / 2) as u16)
                    .collect(),
                (),
            )
        },
    );

    let layout = format!(
        r#"{{"length":{w},"strength":2,"reset":"copy-edge","guard":{GUARD},"sample_bytes":{}}}"#,
        size_of::<T>()
    );
    bench.case("edge_filter", size).run(
        &bench.generic("edge-filter"),
        &layout,
        words(above),
        guarded::<T>(w),
        |edge| {
            let edge = payload(edge);
            restore_samples(edge, above);
            apply_intra_edge_filter_with(backend, edge, w, 2).unwrap();
        },
        |edge, ()| {
            let mut want: Vec<_> = words(above).map(|v| v as u16).collect();
            for (i, value) in want.iter_mut().enumerate().skip(1) {
                let at = |i: usize| u32::from(above[i.min(w - 1)].to_u16());
                *value = ((5 * at(i - 1) + 6 * at(i) + 5 * at(i + 1) + 8) / 16) as u16;
            }
            check_block(edge, w, w, &want);
        },
    );
}

pub(super) fn additional<T: ReconSample>(bench: Bench) {
    let input = samples::<T>(16 * 16 + 16, bench.depth);
    let (a, b) = (&input[..=16], &input[16..=32]);
    smooth(
        bench,
        "smooth_h",
        rect(4, 4),
        IntraSmoothMode::SmoothHorizontal,
        [a, b],
    );
    smooth(
        bench,
        "smooth_v",
        rect(4, 4),
        IntraSmoothMode::SmoothVertical,
        [a, b],
    );
    dip(
        bench,
        "dip_transpose",
        rect(4, 3),
        (2, true),
        [&input[..10], &input[16..36]],
        input[0],
    );
    angular_blend(bench, rect(4, 4), "ibp_dr_zone3", 203, &input);
    paeth(
        bench,
        rect(5, 4),
        35,
        &input[..16],
        &input[16..48],
        input[0],
    );
    palette(bench, rect(2, 2), &input);

    let input = samples::<T>(65, bench.depth);
    bench.shape("edge_corner", (1, 1)).run(
        "edge-corner.scalar",
        r#"{"inputs":3,"outputs":1}"#,
        words(&input[..3]),
        (),
        |()| {
            filter_intra_edge_corner(
                black_box(input[0].to_u16()),
                input[1].to_u16(),
                input[2].to_u16(),
            )
        },
        |(), actual| {
            let weighted: i32 = words(&input[..3]).zip([5, 6, 5]).map(|(v, w)| v * w).sum();
            assert_eq!(actual, ((weighted + 8) / 16) as u16);
        },
    );
    for (name, size, subsample) in [
        ("dc", rect(4, 4), false),
        ("dc_subsampled", rect(6, 5), true),
    ] {
        let (w, h) = (size.width(), size.height());
        let edges = IntraDcEdges::both(&input[..h], &input[1..=w]);
        let step = if subsample { 2 } else { 1 };
        let left: u32 = words(&input[..h]).map(|v| v as u32).sum();
        let above: u32 = words(&input[1..=w]).step_by(step).map(|v| v as u32).sum();
        let count = (h + w / step) as u32;
        let dc = ((left + above + count / 2) / count) as u16;
        let sums_backend = splot_core::simd::SimdBackend::auto()
            .unwrap()
            .kind()
            .as_str();
        let value_case = bench.case(&format!("{name}_value"), size);
        let block_case = bench.case(name, size);
        if value_case.accepts_auto_dispatch() {
            value_case.run(
                &format!("dc.edge-sums.fearless.{sums_backend}+scalar-divide"),
                r#"{"output":"value"}"#,
                words(&input[..h]).chain(words(&input[1..=w])),
                (),
                |()| {
                    if subsample {
                        predict_intra_dc_subsampled_rect_value(bench.depth, size, black_box(edges))
                            .unwrap()
                            .to_u16()
                    } else {
                        predict_intra_dc_rect_value(bench.depth, size, black_box(edges))
                            .unwrap()
                            .to_u16()
                    }
                },
                |(), actual| assert_eq!(actual, dc),
            );
        }
        if block_case.accepts_auto_dispatch() {
            let stride = w + 3;
            block_case.block(
                &format!("dc.edge-sums.fearless.{sums_backend}+scalar-divide-and-fill"),
                stride,
                r#""both-edges""#,
                words(&input[..h]).chain(words(&input[1..=w])),
                |out| {
                    if subsample {
                        predict_intra_dc_subsampled_rect_into(
                            bench.depth,
                            size,
                            edges,
                            out,
                            stride,
                        )
                        .unwrap();
                    } else {
                        predict_intra_dc_rect_into(bench.depth, size, edges, out, stride).unwrap();
                    }
                },
                || (vec![dc; w * h], ()),
            );
        }
        if subsample {
            bench.case("dc_from_edge_sums", size).run(
                "dc-from-edge-sums.scalar",
                r#"{"output":"value","above_step":2}"#,
                [left as i32, above as i32],
                (),
                |()| {
                    predict_intra_dc_value_from_edge_sums::<T>(
                        bench.depth,
                        size,
                        Some(black_box(left)),
                        Some(above),
                    )
                    .unwrap()
                    .to_u16()
                },
                |(), actual| assert_eq!(actual, dc),
            );
        }
    }
}
