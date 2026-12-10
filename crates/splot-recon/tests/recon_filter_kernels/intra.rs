// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    KernelSource, ResolvedBackend, check_output, direction, kernel_timing, qualify,
    restore_samples, sample_bytes, samples,
};
use direction::check_block;
use direction::tables::DR_INTRA_DERIVATIVE;
use splot_recon::*;

#[path = "../../src/intra_dip_oracle.rs"]
mod dip_oracle;

pub(super) fn dc_reference<T: ReconSample>(
    depth: BitDepth,
    size: IntraRectBlockSize,
    left: Option<&[T]>,
    above: Option<&[T]>,
    ibp: bool,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let count = left.map_or(0, <[T]>::len) + above.map_or(0, <[T]>::len);
    let sum: usize = left
        .into_iter()
        .chain(above)
        .flatten()
        .map(|x| usize::from(x.to_u16()))
        .sum();
    let dc = (sum + count / 2)
        .checked_div(count)
        .map_or(1 << (depth.bits() - 1), |value| value as u16);
    let blend = |sample, position, len| {
        let weights: &[u16] = match len {
            8 => &[86, 107],
            16 => &[77, 90, 102, 115],
            _ => unreachable!(),
        };
        let weight = u32::from(weights[position]);
        ((u32::from(dc) * weight + u32::from(sample) * (128 - weight) + 64) / 128) as u16
    };
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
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
        .collect()
}

fn dip<T: ReconSample>(
    host: ResolvedBackend,
    (name, depth, size): (&str, BitDepth, IntraRectBlockSize),
    (mode, transpose): (usize, bool),
    [left, above]: [&[T]; 2],
    corner: T,
) {
    let w = size.width();
    let h = size.height();
    let input = sample_bytes(left)
        .chain(sample_bytes(above))
        .chain(corner.to_u16().to_le_bytes());
    let [l, a] = [left, above].map(|edge| edge.iter().map(|x| x.to_u16()).collect::<Vec<_>>());
    let reference = dip_oracle::spec_dip(
        (w, h, i32::from(depth.max_sample())),
        (mode, transpose),
        &l,
        &a,
        corner.to_u16(),
    );
    let expected: Vec<_> = reference.into_iter().map(|x| x as u16).collect();
    check_block(
        host,
        (name, depth, size),
        w,
        &format!(
            r#"{{"mode":{mode},"transpose":{transpose},"edge_samples":[{},{}]}}"#,
            left.len(),
            above.len()
        ),
        input,
        (
            "predict_intra_dip_rect_into_with",
            KernelSource::Composite,
            true,
        ),
        &expected,
        |out| {
            predict_intra_dip_rect_into_with(
                host.backend(),
                depth,
                size,
                mode,
                transpose,
                IntraDipEdges::new(left, above, corner),
                out,
                w,
            )
            .unwrap();
        },
    );
}

fn angular<T: ReconSample>(
    host: ResolvedBackend,
    (name, depth, size): (&str, BitDepth, IntraRectBlockSize),
    angle: u16,
    input: &[T],
) {
    direction::check_derivatives();
    let width = size.width();
    let count = size.sample_count();
    let (primary, secondary) = (&input[7..7 + count], &input[..count]);
    let expected: Vec<_> = (0..count)
        .map(|i| {
            let (x, y) = (i % width, i / width);
            let (row, column, index) = if angle < 90 {
                (y, x, 90 - angle)
            } else {
                (x, y, angle - 180)
            };
            let distance = (column as u64 + 1) * u64::from(DR_INTRA_DERIVATIVE[usize::from(index)]);
            let divisor = (row as u64 + 1) * 64 + distance;
            let exponent = divisor.ilog2();
            let mantissa = ((divisor * 128 + (1 << (exponent - 1))) >> exponent).min(256);
            let scale = (65_536 + mantissa / 2) / mantissa;
            let shift = exponent + 2;
            let weight = ((distance * scale + (1 << (shift - 1))) >> shift) as u32;
            let [a, b] = [primary[i], secondary[i]].map(|x| u32::from(x.to_u16()));
            ((a * weight + b * (128 - weight) + 64) / 128) as u16
        })
        .collect();
    check_block(
        host,
        (name, depth, size),
        width,
        &format!(r#"{{"angle":{angle},"reset":"copy-primary"}}"#),
        sample_bytes(primary).chain(sample_bytes(secondary)),
        (
            "apply_ibp_dr_blend_rect_with",
            KernelSource::generic(host.backend().kind().as_str()),
            true,
        ),
        &expected,
        |out| {
            restore_samples(out, primary);
            apply_ibp_dr_blend_rect_with(host.backend(), size, angle, out, secondary).unwrap();
        },
    );
}

pub(super) fn blocks<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    size: IntraRectBlockSize,
    input: &[T],
) {
    let backend = host.backend();
    let generic = KernelSource::generic(backend.kind().as_str());
    let w = size.width();
    let n = size.sample_count();
    let (left, above) = (&input[..w], &input[w..2 * w]);
    check_block(
        host,
        ("ibp_dc", depth, size),
        w,
        r#"{"left":true,"above":true}"#,
        sample_bytes(left).chain(sample_bytes(above)),
        ("predict_intra_ibp_dc_rect_into_with", generic, true),
        &dc_reference(depth, size, Some(left), Some(above), true),
        |out| {
            predict_intra_ibp_dc_rect_into_with(
                backend,
                depth,
                size,
                IntraDcEdges::both(left, above),
                out,
                w,
            )
            .unwrap();
        },
    );
    angular(host, ("ibp_dr", depth, size), 45, input);
    dip(
        host,
        ("dip", depth, size),
        (0, false),
        [left, above],
        input[0],
    );

    let (primary, secondary) = (&input[7..7 + n], &input[..n]);
    let average: Vec<_> = primary
        .iter()
        .zip(secondary)
        .map(|(a, b)| (u32::from(a.to_u16()) + u32::from(b.to_u16())).div_ceil(2) as u16)
        .collect();
    check_block(
        host,
        ("average", depth, size),
        w,
        r#"{"reset":"copy-primary"}"#,
        sample_bytes(primary).chain(sample_bytes(secondary)),
        ("average_intra_predictions_with", generic, true),
        &average,
        |out| {
            restore_samples(out, primary);
            average_intra_predictions_with(backend, out, secondary).unwrap();
        },
    );
    let (guard, bits) = (depth.max_sample(), depth.bits());
    let mut edge = vec![T::try_from_u16(guard).unwrap(); w + 2];
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{bits},"length":{w},"strength":2,"reset":"copy-edge","guard":{guard},"offset":1}}"#,
    );
    qualify(
        host,
        &format!("recon/edge_filter/{bits}bit/{w}x{w}"),
        &descriptor,
        sample_bytes(above),
        ("apply_intra_edge_filter_with", generic, true),
        &mut edge,
        |edge| {
            restore_samples(&mut edge[1..=w], above);
            apply_intra_edge_filter_with(backend, &mut edge[1..=w], w, 2).unwrap();
        },
        |edge| {
            let at = |i: usize| u32::from(above[i.min(w - 1)].to_u16());
            let mut reference = vec![guard; w + 2];
            reference[1] = above[0].to_u16();
            for i in 1..w {
                reference[i + 1] = ((5 * at(i - 1) + 6 * at(i) + 5 * at(i + 1) + 8) / 16) as u16;
            }
            check_output(edge, &reference);
        },
    );
}

pub(super) fn extra<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let weights = splot_tables::tables::loop_restoration::DIP_WEIGHTS
        .iter()
        .flatten()
        .flatten()
        .flat_map(|x| x.to_le_bytes());
    assert_eq!(kernel_timing::fingerprint(weights), 0x186c_8744_778d_b9ad);
    let input = samples::<T>(16 * 16 + 16, depth);
    let size = IntraRectBlockSize::new(4, 3).unwrap();
    dip(
        host,
        ("dip_transpose", depth, size),
        (2, true),
        [&input[..10], &input[16..36]],
        input[0],
    );
    angular(
        host,
        (
            "ibp_dr_zone3",
            depth,
            IntraRectBlockSize::new(4, 4).unwrap(),
        ),
        203,
        &input,
    );

    let bits = depth.bits();
    let [left, corner, above] = [input[0], input[1], input[2]].map(ReconSample::to_u16);
    qualify(
        host,
        &format!("recon/edge_corner/{bits}bit/1x1"),
        &format!(r#"{{"version":1,"parity":true,"bit_depth":{bits},"inputs":3}}"#),
        sample_bytes(&input[..3]),
        ("filter_intra_edge_corner", KernelSource::Scalar, false),
        &mut 0,
        |out| *out = filter_intra_edge_corner(std::hint::black_box(left), corner, above),
        |out| {
            assert_eq!(
                *out,
                ((5 * u32::from(left) + 6 * u32::from(corner) + 5 * u32::from(above) + 8) / 16)
                    as u16
            );
        },
    );
}
