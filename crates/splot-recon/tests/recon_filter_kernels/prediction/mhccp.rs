// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

// AV2 § 7.13.6 adapts the factors before multiplication and rounds by magnitude.
fn fixed_product(a: i32, b: i32) -> i32 {
    let extra_bits =
        (a.unsigned_abs().bit_width() + b.unsigned_abs().bit_width()).saturating_sub(29);
    let half = extra_bits / 2;
    let product = (a >> half) * (b >> (extra_bits - half));
    let fractional_bits = MHCCP_BITS - extra_bits;
    let magnitude = (product.abs() + (1 << (fractional_bits - 1))) >> fractional_bits;
    product.signum() * magnitude
}

pub(super) fn blocks<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let (w, n) = (size.width(), size.sample_count());
    let backend = bench.host.backend();
    let depth = bench.depth;
    let q3: Vec<_> = words(input).map(|p| (p * 8) as i16).collect();
    let edge = MhccpEdge {
        linear: &q3[..w],
        centre: &q3[1..=w],
    };
    let targets = [&input[..w], &input[w..2 * w]].map(|edge| {
        edge.iter()
            .map(|sample| sample.to_u16())
            .collect::<Vec<_>>()
    });
    let chroma = targets.each_ref().map(|plane| [plane.as_slice(); 2]);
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
            // AV2 § 7.13.7 statistics and the AVM 1.0.0-638-ga1ec4594d9 solver.
            let expected = match (depth, w) {
                (BitDepth::Eight, 8) => [[65_468, -6, 61], [4_621, 20_173, 47_963]],
                (BitDepth::Eight, 16) => [[65_086, 40, 378], [12_169, -845, 58_157]],
                (BitDepth::Ten, 8) => [[65_432, -39, 154], [-1_886, 897, 53_493]],
                (BitDepth::Ten, 16) => [[65_485, 6, 52], [17_993, 1_012, 33_830]],
                _ => unreachable!(),
            };
            assert_eq!(actual, expected);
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
                    sum.saturating_add(fixed_product(p, term))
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
        let case = bench.case(pair, size);
        let mut state = [guarded::<T>(n), guarded::<T>(n)];
        let reference = case
            .verifying()
            .then(|| [expected(params), expected(second)]);
        if let Some(want) = &reference {
            for (output, want) in state.iter_mut().zip(want) {
                prime_block(output, w, w, want);
            }
        }
        case.run(
            &route,
            &layout,
            inputs(),
            state,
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
                let [want_u, want_v] = reference.unwrap();
                check_block(u, w, w, &want_u);
                check_block(v, w, w, &want_v);
            },
        );
    }
}
