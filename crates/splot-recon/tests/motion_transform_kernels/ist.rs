// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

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
            "\"mutable_state\":\"{state}\",\"guard\":{guard},\"blocks_per_call\":1,\"parity\":true}}"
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
        guard = if sample_bytes == 0 {
            GUARD
        } else {
            i32::from(SAMPLE_GUARD)
        }
    )
}

fn reference(coefs: &[i32], params: SecondaryInverseTransform) -> Vec<i32> {
    let layout = secondary_transform_layout(&params).unwrap();
    let inputs: Vec<_> = coefs
        .iter()
        .zip(layout.inputs)
        .map(|(&coefficient, position)| {
            let quantizer = if position == 0 {
                QUANTIZERS.0
            } else {
                QUANTIZERS.1
            };
            let product =
                (u64::from(coefficient.unsigned_abs()) * u64::from(quantizer)) % (1 << 24);
            let magnitude = ((product + 4) / 8 / u64::from(QUANTIZERS.2)) as i32;
            (magnitude * coefficient.signum()).clamp(-layout.bound, layout.bound - 1)
        })
        .collect();
    let mut block = vec![0; params.w * params.h];
    for (column, &position) in layout.outputs[..layout.width].iter().enumerate() {
        let sum: i64 = layout
            .kernel
            .chunks_exact(layout.width)
            .zip(&inputs)
            .map(|(row, &coefficient)| i64::from(row[column]) * i64::from(coefficient))
            .sum();
        let rounded = (sum.abs() + 64) / 128 * sum.signum();
        block[usize::from(position)] = (rounded as i32).clamp(-layout.bound, layout.bound - 1);
    }
    block
}

fn check_coefficients(label: &str, got: &[i32], expected: &[i32]) {
    assert_eq!(got.len(), expected.len(), "{label}: length");
    for (i, (&a, &b)) in got.iter().zip(expected).enumerate() {
        assert_eq!(a, b, "{label}, coefficient {i}");
    }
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
    let desc = descriptor(params, "secondary-transform-scan", 0, None);
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &desc,
        input_fingerprint: fingerprint(coefs.iter().chain(&dst).flat_map(|v| v.to_le_bytes())),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "ist.scan",
        source: KernelSource::Composite,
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
            let mut guarded = vec![GUARD; dst.len()];
            guarded[1..=active].copy_from_slice(&expected[..active]);
            check_coefficients(&label, dst, &guarded);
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
    let coefficients = vec![GUARD; w * h + 2];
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
        implementation: "ist.scan-primary-add",
        source: KernelSource::Composite,
        production_dispatch: true,
    };
    checked_case(
        &label,
        &fixture,
        &mut (output, coefficients),
        |(out, coeff)| {
            out[1..=w * h].copy_from_slice(black_box(prediction));
            assert!(
                add.add_secondary_quant_with(
                    backend,
                    kernels,
                    setup,
                    black_box(quant),
                    black_box(&mut coeff[1..=w * h]),
                    (black_box(&mut out[1..=w * h]), w),
                    &mut scratch,
                )
                .unwrap(),
                "{label}: add declined"
            );
        },
        |(out, coeff), ()| {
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
            let mut expected: Vec<_> = [SAMPLE_GUARD]
                .into_iter()
                .chain(prediction.iter().map(|p| p.to_u16()))
                .chain([SAMPLE_GUARD])
                .collect();
            transform_reference::add_samples(
                &mut expected,
                (1, w, w),
                depth.max_sample(),
                &residual::reference_outer(&primary, &dequant),
            );
            check_samples(&label, out, &expected);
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
            check_coefficients(&label, coeff, &expected_coeff);
        },
    );
}
