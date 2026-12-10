// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::surface_fixture::{check_guarded_rows, guarded_rows};
use super::{prime_output, qualify, sample_bytes};
use crate::{KernelSource, ResolvedBackend};
use splot_recon::{
    BitDepth, MHCCP_BITS, MhccpEdge, MhccpPredictor, ReconSample, derive_mhccp_params_with,
};

/// Scalar fixed-point multiplication from AV2 § 7.13.6.
fn fixed_product(a: i32, b: i32) -> i32 {
    let extra_bits =
        (a.unsigned_abs().bit_width() + b.unsigned_abs().bit_width()).saturating_sub(29);
    let half = extra_bits / 2;
    let product = (a >> half) * (b >> (extra_bits - half));
    let fractional_bits = MHCCP_BITS - extra_bits;
    let magnitude = (product.abs() + (1 << (fractional_bits - 1))) >> fractional_bits;
    product.signum() * magnitude
}

pub(super) fn run<T: ReconSample>(host: ResolvedBackend, depth: BitDepth, w: usize, input: &[T]) {
    let backend = host.backend();
    let n = w * w;
    let bits = depth.bits();
    let label = |operation| format!("recon/{operation}/{bits}bit/{w}x{w}");
    let q3: Vec<_> = input
        .iter()
        .map(|sample| (sample.to_u16() * 8) as i16)
        .collect();
    let edge = MhccpEdge {
        linear: &q3[..w],
        centre: &q3[1..=w],
    };
    let target: Vec<_> = input[..w].iter().map(|sample| sample.to_u16()).collect();
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{bits},"edge_lengths":[{w},{w}],"planes":2,"input_fractional_bits":3,"output_coefficients":6}}"#,
    );
    qualify(
        host,
        &label("mhccp_derive"),
        &descriptor,
        q3[..=w]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .chain(sample_bytes(&target)),
        ("derive_mhccp_params_with", KernelSource::Composite, true),
        &mut [[0; 3]; 2],
        |coefficients| {
            *coefficients =
                derive_mhccp_params_with(backend, [edge; 2], [[target.as_slice(); 2]; 2], depth);
        },
        |coefficients| {
            let expected = match (depth, w) {
                (BitDepth::Eight, 8) => [65_468, -6, 61],
                (BitDepth::Eight, 16) => [65_086, 40, 378],
                (BitDepth::Ten, 8) => [65_432, -39, 154],
                (BitDepth::Ten, 16) => [65_485, 6, 52],
                _ => unreachable!(),
            };
            assert_eq!(*coefficients, [expected; 2], "AVM 1.0.0-638-ga1ec4594d9");
        },
    );

    let (linear, centre) = (&q3[..n], &q3[1..=n]);
    let second = [-(1 << 15), 1 << 16, 1 << 16];
    let second_predictor = MhccpPredictor::new(second, depth);
    let wide_coeff = 1 << (29 - bits);
    let guard = depth.max_sample();
    let expected = |params: [i32; 3]| {
        let mid = 1 << (bits - 1);
        (0..n)
            .map(|i| {
                let square = (i32::from(centre[i] >> 3).pow(2) + mid) >> bits;
                let terms = [i32::from(linear[i] >> 3), square, mid];
                let prediction = params.into_iter().zip(terms).fold(0_i32, |sum, (p, term)| {
                    sum.saturating_add(fixed_product(p, term))
                });
                prediction.clamp(0, i32::from(guard)) as u16
            })
            .collect::<Vec<_>>()
    };
    let check = |out: &[T], expected: &[u16]| {
        check_guarded_rows(out, (w, w, w), guard, |x, y| expected[y * w + x]);
    };
    let expected_v = expected(second);
    for (params, single, pair) in [
        (
            [1 << 15, -(1 << 14), 1 << 15],
            "mhccp_predict",
            "mhccp_predict_pair",
        ),
        (
            [wide_coeff, -wide_coeff, 1 << 15],
            "mhccp_predict_wide",
            "mhccp_predict_pair_wide",
        ),
    ] {
        let predictor = MhccpPredictor::new(params, depth);
        let expected_u = expected(params);
        let [mut u, mut v] =
            [&expected_u, &expected_v].map(|want| guarded_rows::<T>(want, w, w, guard));
        let initial_u: Vec<_> = sample_bytes(&u).collect();
        let initial_v: Vec<_> = sample_bytes(&v).collect();
        let inputs = || {
            q3[..=n]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .chain(initial_u.iter().copied())
        };
        let layout = format!(
            r#""bit_depth":{bits},"shape":[{w},{w}],"stride":{w},"offset":1,"guard":{guard},"initial":"reference-xor-1","input_fractional_bits":3"#
        );
        let descriptor =
            format!(r#"{{"version":1,"parity":true,{layout},"predictors":[{params:?}]}}"#);
        qualify(
            host,
            &label(single),
            &descriptor,
            inputs(),
            (
                "MhccpPredictor::predict_block_with",
                KernelSource::Composite,
                true,
            ),
            &mut u,
            |u| assert!(predictor.predict_block_with(backend, linear, centre, w, &mut u[1..=n], w)),
            |u| check(u, &expected_u),
        );
        prime_output(&mut u[1..=n], &expected_u);
        let descriptor = format!(
            r#"{{"version":1,"parity":true,{layout},"predictors":[{params:?},{second:?}]}}"#
        );
        qualify(
            host,
            &label(pair),
            &descriptor,
            inputs().chain(initial_v),
            (
                "MhccpPredictor::predict_planes_with",
                KernelSource::Composite,
                true,
            ),
            &mut [&mut u, &mut v],
            |[u, v]| {
                assert!(MhccpPredictor::predict_planes_with(
                    backend,
                    [&predictor, &second_predictor],
                    linear,
                    centre,
                    w,
                    [(&mut u[1..=n], w), (&mut v[1..=n], w)],
                ));
            },
            |[u, v]| {
                check(u, &expected_u);
                check(v, &expected_v);
            },
        );
    }
}
