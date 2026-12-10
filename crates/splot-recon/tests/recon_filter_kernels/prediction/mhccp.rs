// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

pub(super) fn blocks<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let (w, n) = (size.width(), size.sample_count());
    let backend = bench.host.backend();
    let depth = bench.depth;
    let q3: Vec<_> = words(input).map(|p| (p * 8) as i16).collect();
    let edge = MhccpEdge {
        linear: &q3[..w],
        centre: &q3[1..=w],
    };
    let target: Vec<_> = words(&input[..w]).map(|v| v as u16).collect();
    let chroma = [[target.as_slice(); 2]; 2];
    let layout = format!(
        r#"{{"edge_lengths":[{w},{w}],"planes":2,"input_fractional_bits":3,"output_coefficients":6}}"#
    );
    bench.case("mhccp_derive", size).run(
        &bench.generic("mhccp.sums-and-solve"),
        &layout,
        [edge; 2]
            .into_iter()
            .flat_map(|edge| edge.linear.iter().chain(edge.centre))
            .copied()
            .map(i32::from)
            .chain(
                chroma
                    .into_iter()
                    .flatten()
                    .flatten()
                    .copied()
                    .map(i32::from),
            ),
        (),
        |()| derive_mhccp_params_with(backend, [edge; 2], chroma, depth),
        |(), actual| {
            assert_eq!(
                actual.as_slice(),
                mhccp_spec_params([(edge.linear, edge.centre); 2], &chroma, depth)
            );
        },
    );
    let (linear, centre) = (&q3[..n], &q3[1..=n]);
    let wide_coeff = 1 << (29 - depth.bits());
    let second = [-(1 << 15), 1 << 16, 1 << 16];
    let second_predictor = MhccpPredictor::new(second, depth);
    let inputs = || linear.iter().chain(centre).copied().map(i32::from);
    let expected = |params: [i32; 3]| {
        let mid = 1 << (depth.bits() - 1);
        linear
            .iter()
            .zip(centre)
            .map(|(&linear, &centre)| {
                let centre = i32::from(centre >> 3);
                let square = (centre * centre + mid) >> depth.bits();
                let terms = [i32::from(linear >> 3), square, mid];
                let prediction = params.into_iter().zip(terms).fold(0_i32, |sum, (p, term)| {
                    sum.saturating_add(mul_fixed32_adapt(p, term, MHCCP_BITS))
                });
                prediction.clamp(0, i32::from(depth.max_sample())) as u16
            })
            .collect::<Vec<_>>()
    };
    for (params, single, pair, width) in [
        (
            [1 << 15, -(1 << 14), 1 << 15],
            "mhccp_predict",
            "mhccp_predict_pair",
            "narrow",
        ),
        (
            [wide_coeff, -wide_coeff, 1 << 15],
            "mhccp_predict_wide",
            "mhccp_predict_pair_wide",
            "wide",
        ),
    ] {
        let predictor = MhccpPredictor::new(params, depth);
        let route = bench.generic(&format!("mhccp.{width}"));
        let layout = format!(r#"{{"predictor":{params:?},"input_fractional_bits":3}}"#);
        bench.case(single, size).block(
            &route,
            w,
            &layout,
            inputs(),
            |out: &mut [T]| predictor.predict_block_with(backend, linear, centre, w, out, w),
            || (expected(params), true),
        );
        let layout = format!(
            r#"{{"predictors":[{params:?},{second:?}],"input_fractional_bits":3,"sample_bytes":{},"strides":[{w},{w}],"offset":{OFFSET},"guard":{GUARD}}}"#,
            size_of::<T>()
        );
        bench.case(pair, size).run(
            &route,
            &layout,
            inputs(),
            [guarded::<T>(n), guarded::<T>(n)],
            |[u, v]| {
                MhccpPredictor::predict_planes_with(
                    backend,
                    [&predictor, &second_predictor],
                    linear,
                    centre,
                    w,
                    [(payload(u), w), (payload(v), w)],
                )
            },
            |[u, v], written| {
                assert!(written);
                check_block(u, w, w, &expected(params));
                check_block(v, w, w, &expected(second));
            },
        );
    }
}
