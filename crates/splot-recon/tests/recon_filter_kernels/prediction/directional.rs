// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[path = "../../../src/intra_directional_oracle.rs"]
mod oracle;
#[path = "../../../src/intra_directional_tables.rs"]
pub(super) mod tables;

pub(super) fn check_derivatives() {
    // AV2 § 9.2 Dr_Intra_Derivative, serialized as little-endian i32 values.
    let derivatives = tables::DR_INTRA_DERIVATIVE
        .into_iter()
        .flat_map(|value| i32::from(value).to_le_bytes());
    assert_eq!(fingerprint(derivatives), 0xe308_1a25_69ae_a2b2);
}

fn check_tables(idif: bool) {
    check_derivatives();
    if idif {
        // AV2 § 7.13.2.8 Dr_Interp_Filter, serialized as little-endian i32 values.
        let taps = tables::DR_INTERP_FILTER
            .into_iter()
            .flatten()
            .flat_map(i32::to_le_bytes);
        assert_eq!(fingerprint(taps), 0x8fa9_a0e0_200c_9c9d);
    }
}

fn line_route<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, angle: u16) -> String {
    if angle == 45 {
        return "directional.diagonal-copy".to_string();
    }
    let small = size.sample_count() <= 64
        && (angle > 90 && angle < 180
            || (if angle < 90 {
                size.width()
            } else {
                size.height()
            }) <= 8);
    if small {
        bench.generic("directional.packed")
    } else if angle != 135 && T::MAX_VALUE == 255 && bench.avx2() {
        "directional.byte-lines.avx2".to_string()
    } else {
        bench.generic(if angle == 135 {
            "directional.copy-lines"
        } else {
            "directional.lines"
        })
    }
}

fn one_sided<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    (name, angle, idif, mrl): (&str, IntraDirectionalAngle, bool, usize),
    edge: &[T],
    stride: usize,
) {
    let backend = bench.host.backend();
    let params = format!(
        r#"{{"angle":{},"idif":{idif},"mrl":{mrl},"edge_samples":{}}}"#,
        angle.p_angle(),
        edge.len()
    );
    let above = angle.uses_above_edge();
    bench.case(name, size).block(
        &line_route::<T>(bench, size, angle.p_angle()),
        stride,
        &params,
        words(edge),
        |out| {
            if idif {
                let edges = if above {
                    IntraDirectionalAngleIdifEdges::above(edge)
                } else {
                    IntraDirectionalAngleIdifEdges::left(edge)
                };
                if mrl != 0 {
                    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
                        backend,
                        bench.depth,
                        size,
                        angle,
                        edges,
                        mrl,
                        out,
                        stride,
                    )
                    .unwrap();
                } else {
                    predict_intra_directional_angle_rect_one_sided_idif_into_with(
                        backend,
                        bench.depth,
                        size,
                        angle,
                        edges,
                        out,
                        stride,
                    )
                    .unwrap();
                }
            } else {
                let edges = if above {
                    IntraDirectionalAngleEdges::above(edge)
                } else {
                    IntraDirectionalAngleEdges::left(edge)
                };
                predict_intra_directional_angle_rect_into_with(
                    backend,
                    bench.depth,
                    size,
                    angle,
                    edges,
                    out,
                    stride,
                )
                .unwrap();
            }
        },
        || {
            check_tables(idif);
            (
                oracle::one_sided_oracle(bench.depth, size, angle, edge, idif, mrl),
                (),
            )
        },
    );
}

fn middle<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    (name, angle, idif, mrl): (&str, IntraMiddleDirectionalAngle, bool, usize),
    [left, above]: [&[T]; 2],
    stride: usize,
) {
    let backend = bench.host.backend();
    let params = format!(
        r#"{{"angle":{},"idif":{idif},"mrl":{mrl},"edge_samples":[{},{}]}}"#,
        angle.p_angle(),
        left.len(),
        above.len()
    );
    bench.case(name, size).block(
        &line_route::<T>(bench, size, angle.p_angle()),
        stride,
        &params,
        words(left).chain(words(above)),
        |out| {
            if mrl != 0 {
                predict_intra_middle_directional_angle_rect_idif_mrl_into_with(
                    backend,
                    bench.depth,
                    size,
                    angle,
                    IntraMiddleDirectionalAngleIdifMrlEdges::both(left, above),
                    mrl,
                    out,
                    stride,
                )
                .unwrap();
            } else if idif {
                predict_intra_middle_directional_angle_rect_idif_into_with(
                    backend,
                    bench.depth,
                    size,
                    angle,
                    IntraMiddleDirectionalAngleIdifEdges::both(left, above),
                    out,
                    stride,
                )
                .unwrap();
            } else {
                predict_intra_middle_directional_angle_rect_into_with(
                    backend,
                    bench.depth,
                    size,
                    angle,
                    IntraMiddleDirectionalAngleEdges::both(left, above),
                    out,
                    stride,
                )
                .unwrap();
            }
        },
        || {
            check_tables(idif);
            (
                oracle::middle_oracle(bench.depth, size, angle, left, above, idif, mrl),
                (),
            )
        },
    );
}

pub(super) fn blocks<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let w = size.width();
    let diagonal = &input[..2 * w];
    let mut padded_diagonal = vec![diagonal[0]; 2];
    padded_diagonal.extend_from_slice(diagonal);
    padded_diagonal.extend_from_slice(&[diagonal[2 * w - 1]; 2]);
    for (name, angle, idif, edge) in [
        ("directional", IntraDirectionalAngle::D67, false, diagonal),
        (
            "directional_idif",
            IntraDirectionalAngle::D67,
            true,
            &input[..2 * w + 4],
        ),
        (
            "directional_d45",
            IntraDirectionalAngle::D45,
            false,
            diagonal,
        ),
        (
            "directional_d45_idif",
            IntraDirectionalAngle::D45,
            true,
            &padded_diagonal,
        ),
    ] {
        one_sided(bench, size, (name, angle, idif, 0), edge, w);
    }
    middle(
        bench,
        size,
        ("middle", IntraMiddleDirectionalAngle::D113, false, 0),
        [&input[..=w], &input[w..=2 * w]],
        w,
    );
    middle(
        bench,
        size,
        ("middle_idif", IntraMiddleDirectionalAngle::D113, true, 0),
        [&input[..w + 4], &input[w..2 * w + 4]],
        w,
    );
}

pub(super) fn additional<T: ReconSample>(bench: Bench) {
    let input = samples::<T>(64, bench.depth);
    let size = rect(4, 3);
    let stride = size.width() + 3;
    let (w, h) = (size.width(), size.height());
    for (name, direction, edge) in [
        (
            "cardinal_h",
            IntraCardinalDirection::Horizontal,
            &input[..h],
        ),
        (
            "cardinal_v",
            IntraCardinalDirection::Vertical,
            &input[8..8 + w],
        ),
    ] {
        let vertical = direction == IntraCardinalDirection::Vertical;
        let edges = if vertical {
            IntraDirectionalAngleEdges::above(edge)
        } else {
            IntraDirectionalAngleEdges::left(edge)
        };
        let route = if vertical {
            "cardinal.row-copy"
        } else {
            "cardinal.row-fill"
        };
        bench.case(name, size).block(
            route,
            stride,
            &format!(r#""{direction:?}""#),
            words(edge),
            |out| {
                predict_intra_cardinal_directional_rect_into(
                    bench.depth,
                    size,
                    direction,
                    edges,
                    out,
                    stride,
                )
                .unwrap();
            },
            || {
                (
                    raster(w, h, |x, y| edge[if vertical { x } else { y }].to_u16()),
                    (),
                )
            },
        );
    }
    one_sided(
        bench,
        size,
        ("directional_d203", IntraDirectionalAngle::D203, false, 0),
        &input[..w + h],
        stride,
    );
    one_sided(
        bench,
        size,
        ("directional_idif_mrl", IntraDirectionalAngle::D203, true, 2),
        &input[..w + h + 8],
        stride,
    );
    middle(
        bench,
        size,
        ("middle_d135", IntraMiddleDirectionalAngle::D135, false, 0),
        [&input[..=h], &input[32..=32 + w]],
        stride,
    );
    middle(
        bench,
        size,
        (
            "middle_idif_mrl",
            IntraMiddleDirectionalAngle::D157,
            true,
            2,
        ),
        [&input[..h + 6], &input[32..32 + w + 6]],
        stride,
    );
}
