// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    KernelSource, ResolvedBackend, check_output, prime_output, qualify, sample_bytes, samples,
};
use splot_recon::*;

#[path = "../../src/intra_directional_oracle.rs"]
mod oracle;
#[path = "../../src/intra_directional_tables.rs"]
pub(super) mod tables;

pub(super) fn check_derivatives() {
    // AV2 § 9.2 Dr_Intra_Derivative, serialized as little-endian i32 values.
    let values = tables::DR_INTRA_DERIVATIVE
        .into_iter()
        .flat_map(|x| i32::from(x).to_le_bytes());
    assert_eq!(
        super::kernel_timing::fingerprint(values),
        0xe308_1a25_69ae_a2b2
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "The entry and oracle share the strided output."
)]
pub(super) fn check_block<T: ReconSample>(
    host: ResolvedBackend,
    (name, depth, size): (&str, BitDepth, IntraRectBlockSize),
    stride: usize,
    params: &str,
    inputs: impl IntoIterator<Item = u8>,
    identity: (&str, KernelSource<'_>, bool),
    expected: &[u16],
    apply: impl Fn(&mut [T]),
) {
    let (w, h) = (size.width(), size.height());
    assert_eq!(expected.len(), w * h);
    let label = format!("recon/{name}/{}bit/{w}x{h}", depth.bits());
    let guard = depth.max_sample();
    let mut reference = vec![guard; stride * h + 2];
    let mut output = vec![T::try_from_u16(guard).unwrap(); reference.len()];
    for (y, expected) in expected.chunks_exact(w).enumerate() {
        let active = 1 + y * stride..1 + y * stride + w;
        reference[active.clone()].copy_from_slice(expected);
        prime_output(&mut output[active], expected);
    }
    let initial: Vec<_> = sample_bytes(&output).collect();
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"sample_bytes":{},"shape":[{w},{h}],"stride":{stride},"offset":1,"guard":{guard},"initial":"reference-xor-1","parameters":{params}}}"#,
        depth.bits(),
        size_of::<T>(),
    );
    qualify(
        host,
        &label,
        &descriptor,
        inputs.into_iter().chain(initial),
        identity,
        &mut output,
        |out| apply(&mut out[1..=stride * h]),
        |out| check_output(out, &reference),
    );
}

fn one_sided<T: ReconSample>(
    host: ResolvedBackend,
    (depth, size, stride): (BitDepth, IntraRectBlockSize, usize),
    (name, angle, idif, mrl): (&str, IntraDirectionalAngle, bool, usize),
    edge: &[T],
) {
    let backend = host.backend();
    let params = format!(
        r#"{{"angle":{},"idif":{idif},"mrl":{mrl},"edge_samples":{}}}"#,
        angle.p_angle(),
        edge.len(),
    );
    let expected = oracle::one_sided_oracle(depth, size, angle, edge, idif, mrl);
    let above = angle.uses_above_edge();
    macro_rules! measure {
        ($entry:ident, $($arg:expr),+ $(,)?) => {
            check_block(
                host, (name, depth, size), stride, &params, sample_bytes(edge),
                (stringify!($entry), KernelSource::Composite, true),
                &expected, |out| $entry($($arg,)+ out, stride).unwrap(),
            )
        };
    }
    if idif {
        let edges = if above {
            IntraDirectionalAngleIdifEdges::above(edge)
        } else {
            IntraDirectionalAngleIdifEdges::left(edge)
        };
        if mrl != 0 {
            measure!(
                predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with,
                backend,
                depth,
                size,
                angle,
                edges,
                mrl
            );
        } else {
            measure!(
                predict_intra_directional_angle_rect_one_sided_idif_into_with,
                backend,
                depth,
                size,
                angle,
                edges
            );
        }
    } else {
        let edges = if above {
            IntraDirectionalAngleEdges::above(edge)
        } else {
            IntraDirectionalAngleEdges::left(edge)
        };
        measure!(
            predict_intra_directional_angle_rect_into_with,
            backend,
            depth,
            size,
            angle,
            edges
        );
    }
}

fn middle<T: ReconSample>(
    host: ResolvedBackend,
    (depth, size, stride): (BitDepth, IntraRectBlockSize, usize),
    (name, angle, idif, mrl): (&str, IntraMiddleDirectionalAngle, bool, usize),
    [left, above]: [&[T]; 2],
) {
    let backend = host.backend();
    let params = format!(
        r#"{{"angle":{},"idif":{idif},"mrl":{mrl},"edge_samples":[{},{}]}}"#,
        angle.p_angle(),
        left.len(),
        above.len(),
    );
    let expected = oracle::middle_oracle(depth, size, angle, left, above, idif, mrl);
    macro_rules! measure {
        ($entry:ident, $($arg:expr),+ $(,)?) => {
            check_block(
                host, (name, depth, size), stride, &params, sample_bytes(left).chain(sample_bytes(above)),
                (stringify!($entry), KernelSource::Composite, true),
                &expected, |out| $entry($($arg,)+ out, stride).unwrap(),
            )
        };
    }
    if mrl != 0 {
        measure!(
            predict_intra_middle_directional_angle_rect_idif_mrl_into_with,
            backend,
            depth,
            size,
            angle,
            IntraMiddleDirectionalAngleIdifMrlEdges::both(left, above),
            mrl
        );
    } else if idif {
        measure!(
            predict_intra_middle_directional_angle_rect_idif_into_with,
            backend,
            depth,
            size,
            angle,
            IntraMiddleDirectionalAngleIdifEdges::both(left, above)
        );
    } else {
        measure!(
            predict_intra_middle_directional_angle_rect_into_with,
            backend,
            depth,
            size,
            angle,
            IntraMiddleDirectionalAngleEdges::both(left, above)
        );
    }
}

pub(super) fn blocks<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    size: IntraRectBlockSize,
    input: &[T],
) {
    check_derivatives();
    // AV2 § 7.13.2.8 Dr_Interp_Filter, serialized as little-endian i32 values.
    let taps = tables::DR_INTERP_FILTER
        .into_iter()
        .flatten()
        .flat_map(i32::to_le_bytes);
    assert_eq!(
        super::kernel_timing::fingerprint(taps),
        0x8fa9_a0e0_200c_9c9d
    );
    let w = size.width();
    let shape = (depth, size, w);
    let diagonal = &input[..2 * w];
    let mut padded = vec![diagonal[0]; 2];
    padded.extend_from_slice(diagonal);
    padded.extend_from_slice(&[diagonal[2 * w - 1]; 2]);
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
            &padded,
        ),
    ] {
        one_sided(host, shape, (name, angle, idif, 0), edge);
    }
    middle(
        host,
        shape,
        ("middle", IntraMiddleDirectionalAngle::D113, false, 0),
        [&input[..=w], &input[w..=2 * w]],
    );
    middle(
        host,
        shape,
        ("middle_idif", IntraMiddleDirectionalAngle::D113, true, 0),
        [&input[..w + 4], &input[w..2 * w + 4]],
    );
}

pub(super) fn extra<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let input = samples::<T>(64, depth);
    let size = IntraRectBlockSize::new(4, 3).unwrap();
    let (w, h) = (size.width(), size.height());
    let stride = w + 3;
    let shape = (depth, size, stride);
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
        let expected: Vec<_> = (0..w * h)
            .map(|i| edge[if vertical { i % w } else { i / w }].to_u16())
            .collect();
        check_block(
            host,
            (name, depth, size),
            stride,
            &format!(
                r#"{{"direction":"{direction:?}","edge_samples":{}}}"#,
                edge.len()
            ),
            sample_bytes(edge),
            (
                "predict_intra_cardinal_directional_rect_into",
                KernelSource::Scalar,
                false,
            ),
            &expected,
            |out| {
                predict_intra_cardinal_directional_rect_into(
                    depth, size, direction, edges, out, stride,
                )
                .unwrap()
            },
        );
    }
    one_sided(
        host,
        shape,
        ("directional_d203", IntraDirectionalAngle::D203, false, 0),
        &input[..w + h],
    );
    one_sided(
        host,
        shape,
        ("directional_idif_mrl", IntraDirectionalAngle::D203, true, 2),
        &input[..w + h + 8],
    );
    middle(
        host,
        shape,
        ("middle_d135", IntraMiddleDirectionalAngle::D135, false, 0),
        [&input[..=h], &input[32..=32 + w]],
    );
    middle(
        host,
        shape,
        (
            "middle_idif_mrl",
            IntraMiddleDirectionalAngle::D157,
            true,
            2,
        ),
        [&input[..h + 6], &input[32..32 + w + 6]],
    );
}
