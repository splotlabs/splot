// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, checked_case, fingerprint, selected_case};

const GUARD: i32 = i32::MIN;
const SAMPLE_GUARD: u16 = 165;
const QUANTIZERS: (u32, u32, u32) = (192, 224, 4);
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn run<T: ReconSample>(
    selection: Selection,
    depth: BitDepth,
    w: usize,
    coefs: &[i32],
    prediction: &[T],
) {
    let mut params = SecondaryInverseTransform {
        w,
        h: w,
        n: if w == 4 { 8 } else { 32 },
        kernel: 0,
        sec_tx_type: 1,
        primary_scan_class: TransformClass::TwoD,
        transpose: false,
        bit_depth: depth,
    };
    scan_case(selection, params, &coefs[..params.n], "scan");
    add_case(
        selection,
        params,
        &coefs[..params.n],
        prediction,
        (0, "add"),
    );
    if w <= 8 {
        for (wide, transpose, name) in [
            (false, true, "scan-transposed"),
            (true, false, "scan-wide"),
            (true, true, "scan-wide-transposed"),
        ] {
            if wide && depth == BitDepth::Eight {
                continue;
            }
            let quant: [i32; 32] = std::array::from_fn(|i| {
                let value = if wide { 7000 } else { 100 } + 11 * i as i32;
                if i % 2 == 0 { value } else { -value }
            });
            params.transpose = transpose;
            scan_case(selection, params, &quant[..params.n], name);
        }
    }
    if w == 8 || w == 16 {
        params.n = 20;
        params.transpose = w == 16;
        scan_case(selection, params, &coefs[..params.n], "scan-reduced");
        add_case(
            selection,
            params,
            &coefs[..params.n],
            prediction,
            (if w == 16 { 3 } else { 0 }, "add-reduced"),
        );
    }
    if w == 16 {
        params.h = 8;
        params.n = 32;
        params.kernel = 1;
        params.sec_tx_type = 2;
        scan_case(selection, params, &coefs[..params.n], "scan-transposed");
        if depth == BitDepth::Ten {
            let quant = [7000; 32];
            add_case(
                selection,
                params,
                &quant,
                &prediction[..128],
                (0, "add-wide-transposed"),
            );
        }
    }
}

fn descriptor(
    params: SecondaryInverseTransform,
    operation: &str,
    sample_bytes: usize,
    primary: Option<usize>,
) -> String {
    let (w, h) = (params.w, params.h);
    let primary = primary.map_or_else(|| "null".to_owned(), |id| id.to_string());
    format!(
        concat!(
            "{{\"version\":1,\"operation\":\"{operation}\",\"bit_depth\":{},\"shape\":[{w},{h}],",
            "\"strides\":[{w}],\"offsets\":[1],\"units\":\"samples\",\"sample_bytes\":{sample_bytes},",
            "\"seed\":{SAMPLE_SEED},\"coefficient_count\":{},\"primary_tx_type\":{primary},",
            "\"scan\":\"two-d\",\"ist_kernel\":{},\"secondary_tx_type\":{},\"transpose\":{},",
            "\"dc_quant\":{},\"ac_quant\":{},\"dq_denom\":{},\"cache_mode\":\"repeated\",",
            "\"mutable_state\":\"{state}\",\"guard\":{GUARD},\"blocks_per_call\":1,\"parity\":true}}"
        ),
        params.bit_depth.bits(),
        params.n,
        params.kernel,
        params.sec_tx_type,
        params.transpose,
        QUANTIZERS.0,
        QUANTIZERS.1,
        QUANTIZERS.2,
        w = w,
        h = h,
        operation = operation,
        sample_bytes = sample_bytes,
        SAMPLE_SEED = SAMPLE_SEED,
        primary = primary,
        state = if sample_bytes == 0 {
            "overwrite-active-rows"
        } else {
            "copy-before-add"
        },
        GUARD = GUARD
    )
}

fn reference(coefs: &[i32], params: SecondaryInverseTransform) -> Vec<i32> {
    let mut block = vec![0; params.w * params.h];
    let scan = coefficient_scan_slice(params.w, params.h, params.primary_scan_class).unwrap();
    for (&position, &coefficient) in scan.iter().zip(coefs) {
        let quantizer = if position == 0 {
            QUANTIZERS.0
        } else {
            QUANTIZERS.1
        };
        block[usize::from(position)] =
            dequant_coefficient(coefficient, quantizer, QUANTIZERS.2, params.bit_depth);
    }
    transform_oracle::reference_secondary_transform(&mut block, &params).unwrap();
    block
}

fn scan_case(
    (policy, resolved): Selection,
    params: SecondaryInverseTransform,
    coefs: &[i32],
    name: &str,
) {
    let (w, h, depth) = (params.w, params.h, params.bit_depth);
    let label = format!("ist/{}/{w}x{h}/{name}", depth.bits());
    if !selected_case(&label) {
        return;
    }
    let (backend, kernels) = (resolved.backend(), KernelSelection::of(resolved));
    let mut dst = vec![GUARD; w * h + 2];
    let route = transform_oracle::secondary_scan_route(
        backend,
        kernels,
        coefs,
        QUANTIZERS,
        &params,
        &mut dst[1..=w * h],
    )
    .unwrap();
    assert_ne!(route, "unknown", "{label}");
    dst.fill(GUARD);
    let implementation = format!("ist.{route}.{}", backend.kind().as_str());
    let desc = descriptor(params, "secondary-transform-scan", 0, None);
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &desc,
        input_fingerprint: fingerprint(coefs.iter().chain(&dst).flat_map(|v| v.to_le_bytes())),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        production_dispatch: true,
    };
    checked_case(
        &label,
        &fixture,
        &mut dst[..],
        |dst| {
            secondary_inverse_transform_scan_with(
                backend,
                kernels,
                black_box(coefs),
                QUANTIZERS,
                black_box(&params),
                black_box(&mut dst[1..=w * h]),
            )
            .unwrap()
        },
        |dst, written| {
            let expected = reference(coefs, params);
            let active = w * if w >= 8 && h >= 8 { 8 } else { 4 };
            assert_eq!(written, active, "{label}: written prefix");
            assert_eq!(
                route.ends_with("-wide"),
                name.contains("wide"),
                "{label}: {route}"
            );
            let mut guarded = vec![GUARD; dst.len()];
            guarded[1..=active].copy_from_slice(&expected[..active]);
            transform::check_coefficients(&label, dst, &guarded);
        },
    );
}

fn add_case<T: ReconSample>(
    (policy, resolved): Selection,
    params: SecondaryInverseTransform,
    coefs: &[i32],
    prediction: &[T],
    (primary, name): (usize, &str),
) {
    let (w, h, depth) = (params.w, params.h, params.bit_depth);
    let label = format!("ist/{}/{w}x{h}/{name}", depth.bits());
    if !selected_case(&label) {
        return;
    }
    let (backend, kernels) = (resolved.backend(), KernelSelection::of(resolved));
    let add = InverseTransformAdd::new(primary, w.ilog2(), h.ilog2(), false).unwrap();
    let setup = (QUANTIZERS, &params);
    let quant = SecondaryQuant::Scan(coefs);
    let mut scratch = [[0; 1024]; 2];
    let guard = T::try_from_u16(SAMPLE_GUARD).unwrap();
    let mut output = vec![guard; w * h + 2];
    output[1..=w * h].copy_from_slice(prediction);
    let mut coefficients = vec![GUARD; w * h + 2];
    let routes = add
        .add_secondary_route(
            backend,
            kernels,
            setup,
            quant,
            &mut coefficients[1..=w * h],
            (&mut output[1..=w * h], w),
            &mut scratch,
        )
        .unwrap();
    assert!(routes.len() >= 2, "{label}: {routes:?}");
    coefficients.fill(GUARD);
    output[1..=w * h].copy_from_slice(prediction);
    let implementation = format!("ist.{}.{}", routes.join("."), backend.kind().as_str());
    let desc = descriptor(
        params,
        "secondary-transform-add",
        size_of::<T>(),
        Some(primary),
    );
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &desc,
        input_fingerprint: fingerprint(
            coefs
                .iter()
                .chain(&coefficients)
                .flat_map(|v| v.to_le_bytes())
                .chain(output.iter().flat_map(|v| v.to_u16().to_le_bytes())),
        ),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        production_dispatch: true,
    };
    checked_case(
        &label,
        &fixture,
        &mut (output, coefficients),
        |(out, coeff)| {
            out[1..=w * h].copy_from_slice(black_box(prediction));
            add.add_secondary_quant_with(
                backend,
                kernels,
                setup,
                black_box(quant),
                black_box(&mut coeff[1..=w * h]),
                (black_box(&mut out[1..=w * h]), w),
                &mut scratch,
            )
            .unwrap()
        },
        |(out, coeff), added| {
            assert!(added, "{label}: add declined");
            assert_eq!(
                routes[0].ends_with("-wide"),
                name.contains("wide"),
                "{label}: {routes:?}"
            );
            let dequant = reference(coefs, params);
            let primary = InverseTransform2dOuter::resolve(
                primary,
                w.ilog2(),
                h.ilog2(),
                false,
                false,
                depth,
                None,
            )
            .unwrap();
            let expected = transform_oracle::outer(&primary, &dequant).unwrap();
            check_samples(
                &label,
                out,
                &transform::clipped_add(prediction, &expected, depth),
            );
            let mut expected_coeff = vec![GUARD; coeff.len()];
            let active = if w >= 8 && h >= 8 { 8 } else { 4 };
            let cols = if w >= 16 { 8 } else { w };
            for (row, want) in dequant
                .chunks_exact(w)
                .zip(expected_coeff[1..].chunks_exact_mut(cols))
                .take(active)
            {
                want.copy_from_slice(&row[..cols]);
            }
            transform::check_coefficients(&label, coeff, &expected_coeff);
        },
    );
}
