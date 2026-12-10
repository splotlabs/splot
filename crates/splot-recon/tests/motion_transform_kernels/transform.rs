// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, checked_case, fingerprint, measure_case, selected_case, verify_case};

const GUARD: u16 = 165;
const RESIDUAL_GUARD: i32 = i32::MIN;

type Selection = (SimdPolicy, ResolvedBackend);

fn route_id(backend: SimdBackend, route: &str) -> String {
    assert_ne!(route, "unknown");
    format!("transform.{route}.{}", backend.kind().as_str())
}

pub(super) fn add_id<T: ReconSample>(
    backend: SimdBackend,
    add: InverseTransformAdd,
    coefficients: &[i32],
    dequant: (Option<FlatDequant>, BitDepth),
    dst: (&mut [T], usize),
    scratch: &mut InverseTransformAddScratch,
) -> String {
    route_id(
        backend,
        add.add_with_route(backend, coefficients, dequant, dst, scratch)
            .unwrap(),
    )
}

pub(super) fn transform_adds<T: ReconSample>(
    selection: Selection,
    depth: BitDepth,
    w: usize,
    coefficients: &[i32],
    prediction: &[T],
    check_only: bool,
) {
    transform_add_cases::<_, false>(selection, depth, w, coefficients, prediction, check_only);
    if w == 16 {
        transform_add_cases::<_, true>(selection, depth, w, coefficients, prediction, check_only);
    }
}

fn transform_add_cases<T: ReconSample, const SHARED: bool>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
    w: usize,
    coefficients: &[i32],
    prediction: &[T],
    check_only: bool,
) {
    let backend = resolved.backend();
    let log = w.ilog2();
    let add = InverseTransformAdd::new(0, log, log, false).unwrap();
    let guard = T::try_from_u16(GUARD).unwrap();
    let mut dst = vec![guard; prediction.len() + 1];
    let mut scratch = [[0; 1024]; 2];
    let flat = FlatDequant::new(192, 224, 4).unwrap();
    let mut low_energy = vec![0; w + 1];
    low_energy[0] = 8;
    low_energy[1] = -3;
    low_energy[w] = 4;
    let saturated = vec![8192; coefficients.len()];
    let row_saturated = vec![3500; coefficients.len()];
    let cases = [
        ("restore-prediction", &[][..], true),
        ("add-dc", &coefficients[..1], false),
        ("add-prefix", &coefficients[..=w], false),
        ("add-dense", coefficients, false),
        ("add-sparse", &low_energy, false),
        ("add-zero", &[][..], false),
        ("add-saturation", &saturated, false),
        ("add-row-saturation", &row_saturated, false),
    ];
    for (name, quant, copy_only) in cases {
        if matches!(name, "add-saturation" | "add-row-saturation")
            && (depth != BitDepth::Ten || w != 32)
        {
            continue;
        }
        if SHARED && name != "add-dense" {
            continue;
        }
        let workload_id = format!("transform/{}/{w}x{w}/{name}", depth.bits());
        let label = if SHARED {
            format!("{workload_id}-shared")
        } else {
            workload_id.clone()
        };
        if !check_only && !selected_case(&label) {
            continue;
        }
        let reset_in_call = copy_only || !quant.is_empty();
        dst[..prediction.len()].copy_from_slice(prediction);
        let state = match (copy_only, reset_in_call) {
            (true, _) => "copy-only",
            (_, true) => "copy-before-add",
            _ => "no-write-expected",
        };
        let pixels = w * w;
        let bytes = size_of::<T>();
        let logical_bytes = match (copy_only, reset_in_call) {
            (true, _) => 2 * pixels * bytes,
            (_, true) => 4 * pixels * bytes + size_of_val(quant),
            _ => 0,
        };
        let pixels_per_call = if reset_in_call {
            format!(r#""pixels_per_call":{pixels},"#)
        } else {
            String::new()
        };
        let descriptor = format!(
            r#"{{"version":1,"operation":"inverse-transform-add","bit_depth":{},"shape":[{w},{w}],
            "strides":[{w}],"offsets":[0],"units":"samples","sample_bytes":{bytes},
            "seed":{SAMPLE_SEED},"guard":{GUARD},"pattern":"{name}","transform":"dct-dct",
            "dc_quant":192,"ac_quant":224,"dq_denom":4,"coefficient_count":{},
            "mutable_state":"{state}","cache_mode":"repeated","logical_bytes_per_call":{logical_bytes},
            "copy_control":"transform/{}/{w}x{w}/restore-prediction","blocks_per_call":1,
            {pixels_per_call}"parity":true}}"#,
            depth.bits(),
            quant.len(),
            depth.bits()
        )
        .replace('\n', "");
        let fingerprint = fingerprint(
            quant.iter().flat_map(|v| v.to_le_bytes()).chain(
                prediction
                    .iter()
                    .chain(&dst)
                    .flat_map(|v| v.to_u16().to_le_bytes()),
            ),
        );
        let implementation = if copy_only {
            "copy-only".to_owned()
        } else if SHARED {
            route_id(backend, "shared-add")
        } else {
            let mut probe = dst.clone();
            add_id(
                backend,
                add,
                quant,
                (Some(flat), depth),
                (&mut probe, w),
                &mut scratch,
            )
        };
        let fixture = Fixture {
            workload_id: &workload_id,
            descriptor: &descriptor,
            input_fingerprint: fingerprint,
            implementation: &implementation,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: !copy_only && !SHARED,
        };
        let mut run = |dst: &mut [T]| {
            if reset_in_call {
                dst[..prediction.len()].copy_from_slice(black_box(prediction));
            }
            let config = (Some(flat), depth);
            let added = if SHARED {
                add.add_shared_for_fixture(
                    backend,
                    black_box(quant),
                    config,
                    (black_box(&mut *dst), w),
                    &mut scratch,
                )
            } else {
                copy_only
                    || add.add_with(
                        backend,
                        black_box(quant),
                        config,
                        black_box(&mut *dst),
                        w,
                        &mut scratch,
                    )
            };
            black_box(dst);
            added
        };
        let mut verify = || {
            let mut expected: Vec<_> = prediction.iter().map(|v| v.to_u16()).collect();
            expected.push(GUARD);
            if !quant.is_empty() {
                let mut dequant: Vec<_> = quant
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| dequant_coefficient(v, if i == 0 { 192 } else { 224 }, 4, depth))
                    .collect();
                dequant.resize(quant.len().next_multiple_of(w), 0);
                if name == "add-saturation" {
                    assert!(
                        dequant.iter().any(|&v| i16::try_from(v).is_err()),
                        "{label}"
                    );
                }
                if name == "add-row-saturation" {
                    assert!(dequant.iter().all(|&v| i16::try_from(v).is_ok()));
                    if backend.kind() == splot_core::simd::SelectedBackend::Neon {
                        assert!(
                            implementation.contains("wide-rows-shared-columns"),
                            "{label}: {implementation}"
                        );
                    }
                    if backend.kind() == splot_core::simd::SelectedBackend::Avx2 {
                        assert!(
                            implementation.contains("row-decline-shared"),
                            "{label}: {implementation}"
                        );
                    }
                }
                for (value, delta) in expected.iter_mut().zip(
                    transform_oracle::outer(
                        &InverseTransform2dOuter::resolve(0, log, log, false, false, depth, None)
                            .unwrap(),
                        &dequant,
                    )
                    .unwrap(),
                ) {
                    *value =
                        (i32::from(*value) + delta).clamp(0, i32::from(depth.max_sample())) as u16;
                }
            }
            if reset_in_call {
                dst[..prediction.len()].fill(guard);
            }
            for _ in 0..2 {
                assert!(run(&mut dst), "{label}");
                check_samples(&label, &dst, &expected);
            }
            dst[..prediction.len()].copy_from_slice(prediction);
        };
        if check_only {
            verify();
            continue;
        }
        if verify_case(&label, &fixture, verify) {
            continue;
        }
        measure_case(&label, Some(&fixture), || {
            black_box(run(&mut dst));
        });
    }
}

#[test]
fn transform_add_matrix_parity() {
    let selection = policy_and_backend();
    check_transforms::<u8>(selection, BitDepth::Eight);
    check_transforms::<u16>(selection, BitDepth::Ten);
}

fn check_transforms<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let prediction = samples::<T>(depth);
    let coefs = quantized_samples(depth);
    for w in [4, 8, 16, 32] {
        let pixels = w * w;
        transform_adds(
            selection,
            depth,
            w,
            &coefs[..pixels],
            &prediction[..pixels],
            true,
        );
    }
}

pub(super) fn residual_case(
    label: &str,
    (policy, resolved): Selection,
    params: &InverseTransform2dOuter,
    coefs: &[i32],
    tx: usize,
) {
    if !selected_case(label) {
        return;
    }
    let backend = resolved.backend();
    let (w, h) = (1 << params.log2_width, 1 << params.log2_height);
    let mut dst = vec![RESIDUAL_GUARD; w * h + 2];
    let mut scratch = [0; 1024];
    let route =
        inverse_transform_2d_outer_route(backend, params, coefs, &mut dst[1..=w * h], &mut scratch)
            .unwrap();
    dst.fill(RESIDUAL_GUARD);
    let implementation = route_id(backend, route);
    let descriptor = format!(
        concat!(
            "{{\"version\":1,\"operation\":\"inverse-transform-residual\",\"bit_depth\":{},",
            "\"shape\":[{w},{h}],\"strides\":[{w}],\"offsets\":[1],\"units\":\"samples\",",
            "\"seed\":{SAMPLE_SEED},\"coefficient_count\":{},\"plane_tx_type\":{tx},",
            "\"row_shift\":{},\"column_shift\":{},\"lossless\":{},\"dpcm\":\"{:?}\",",
            "\"mutable_state\":\"overwrite\",\"cache_mode\":\"repeated\",",
            "\"blocks_per_call\":1,\"pixels_per_call\":{},\"parity\":true}}"
        ),
        params.bit_depth.bits(),
        coefs.len(),
        params.row_shift,
        params.col_shift,
        params.lossless,
        params.dpcm,
        w * h,
        w = w,
        h = h,
        tx = tx,
        SAMPLE_SEED = SAMPLE_SEED,
    );
    let fixture = Fixture {
        workload_id: label,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(coefs.iter().chain(&dst).flat_map(|v| v.to_le_bytes())),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        production_dispatch: true,
    };
    checked_case(
        label,
        &fixture,
        &mut dst[..],
        |dst| {
            inverse_transform_2d_outer_with_scratch_and_backend(
                backend,
                black_box(params),
                black_box(coefs),
                black_box(&mut dst[1..=w * h]),
                &mut scratch,
            )
            .unwrap();
            black_box(dst);
        },
        |dst, ()| {
            let want = transform_oracle::outer(params, coefs).unwrap();
            assert_eq!(
                (dst[0], dst[w * h + 1]),
                (RESIDUAL_GUARD, RESIDUAL_GUARD),
                "{label}: guard"
            );
            check_coefficients(label, &dst[1..=w * h], &want);
        },
    );
}

pub(super) fn check_coefficients(label: &str, actual: &[i32], expected: &[i32]) {
    assert_eq!(actual.len(), expected.len(), "{label}: length");
    for (i, (&have, &want)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            have, want,
            "{label}: coefficient {i}, seed {SAMPLE_SEED:#x}"
        );
    }
}

pub(super) fn fused_case<T: ReconSample>(
    label: &str,
    (policy, resolved): Selection,
    (depth, w, h, tx, ddt): (BitDepth, usize, usize, usize, bool),
    (coefs, prediction): (&[i32], &[T]),
    pre_dequantized: bool,
) {
    if !selected_case(label) {
        return;
    }
    let backend = resolved.backend();
    let (lw, lh) = (w.ilog2(), h.ilog2());
    let params = InverseTransform2dOuter::resolve(tx, lw, lh, ddt, false, depth, None).unwrap();
    let add = InverseTransformAdd::new(tx, lw, lh, ddt).unwrap();
    let flat = FlatDequant::new(192, 224, 4).unwrap();
    let dequant: Vec<_> = coefs
        .iter()
        .enumerate()
        .map(|(i, &v)| dequant_coefficient(v, if i == 0 { 192 } else { 224 }, 4, depth))
        .collect();
    let (input, config) = if pre_dequantized {
        (&dequant[..], (None, depth))
    } else {
        (coefs, (Some(flat), depth))
    };
    let guard = T::try_from_u16(GUARD).unwrap();
    let mut dst = vec![guard; w * h + 2];
    dst[1..=w * h].copy_from_slice(prediction);
    let mut probe = dst.clone();
    let mut scratch = [[0; 1024]; 2];
    let implementation = add_id(
        backend,
        add,
        input,
        config,
        (&mut probe[1..=w * h], w),
        &mut scratch,
    );
    let descriptor = format!(
        concat!(
            "{{\"version\":1,\"operation\":\"inverse-transform-add\",\"bit_depth\":{},",
            "\"shape\":[{w},{h}],\"strides\":[{w}],\"offsets\":[1],\"units\":\"samples\",",
            "\"sample_bytes\":{},\"seed\":{SAMPLE_SEED},\"coefficient_count\":{},",
            "\"plane_tx_type\":{tx},\"use_ddt\":{ddt},\"pre_dequantized\":{pre_dequantized},",
            "\"dc_quant\":192,\"ac_quant\":224,\"dq_denom\":4,\"guard\":{GUARD},",
            "\"mutable_state\":\"copy-before-add\",\"cache_mode\":\"repeated\",",
            "\"blocks_per_call\":1,\"pixels_per_call\":{},\"parity\":true}}"
        ),
        depth.bits(),
        size_of::<T>(),
        coefs.len(),
        w * h,
        w = w,
        h = h,
        tx = tx,
        ddt = ddt,
        pre_dequantized = pre_dequantized,
        SAMPLE_SEED = SAMPLE_SEED,
        GUARD = GUARD,
    );
    let fixture = Fixture {
        workload_id: label,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(
            input
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .chain(dst.iter().flat_map(|v| v.to_u16().to_le_bytes())),
        ),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        production_dispatch: true,
    };
    checked_case(
        label,
        &fixture,
        &mut dst[..],
        |dst| {
            dst[1..=w * h].copy_from_slice(black_box(prediction));
            let added = add.add_with(
                backend,
                black_box(input),
                config,
                black_box(&mut dst[1..=w * h]),
                w,
                &mut scratch,
            );
            black_box(dst);
            added
        },
        |dst, added| {
            assert!(added, "{label}: add declined");
            let expected = transform_oracle::outer(&params, &dequant).unwrap();
            check_samples(label, dst, &clipped_add(prediction, &expected, depth));
        },
    );
}

pub(super) fn clipped_add<T: ReconSample>(
    prediction: &[T],
    residual: &[i32],
    depth: BitDepth,
) -> Vec<u16> {
    [GUARD]
        .into_iter()
        .chain(prediction.iter().zip(residual).map(|(value, delta)| {
            (i32::from(value.to_u16()) + delta).clamp(0, i32::from(depth.max_sample())) as u16
        }))
        .chain([GUARD])
        .collect()
}

pub(super) fn extra_cases(selection: Selection) {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let coefs = quantized_samples(depth);
        let prediction = samples::<u16>(depth);
        let quant: Vec<i32> = (0..128).map(|i| i % 255 - 123).collect();
        transform_coefficients::run(selection, 16, 8, depth, &quant, &coefs[..128]);
        for (w, h) in [(64usize, 8usize), (8, 64)] {
            let shape = InverseTransform2dOuter::resolve(
                0,
                w.ilog2(),
                h.ilog2(),
                false,
                false,
                depth,
                None,
            )
            .unwrap();
            residual_case(
                &format!("transform/{}/{w}x{h}/dct", depth.bits()),
                selection,
                &shape,
                &coefs[..w.min(32) * h.min(32)],
                0,
            );
        }
        for (name, direction) in [
            ("post-dpcm-h", DpcmDirection::Horizontal),
            ("post-dpcm-v", DpcmDirection::Vertical),
        ] {
            let shape =
                InverseTransform2dOuter::resolve(0, 3, 3, false, false, depth, Some(direction))
                    .unwrap();
            residual_case(
                &format!("transform/{}/8x8/{name}", depth.bits()),
                selection,
                &shape,
                &coefs[..16],
                0,
            );
        }
        fused_case(
            &format!("transform/{}/16x8/add-mixed", depth.bits()),
            selection,
            (depth, 16, 8, 2, false),
            (&coefs[..128], &prediction[..128]),
            false,
        );
        if depth == BitDepth::Eight {
            fused_case(
                "transform/8/8x8/add-word-dct",
                selection,
                (depth, 8, 8, 0, false),
                (&coefs[..64], &prediction[..64]),
                false,
            );
        }
    }
}

#[test]
fn invalid_transform_fixture_inputs_return_errors() {
    let backend = selected_backend().backend();
    let depth = BitDepth::Eight;
    let mut dst = [165u8; 16];
    let mut scratch = [[0; 1024]; 2];
    let add = InverseTransformAdd::new(0, 2, 2, false).unwrap();
    assert!(!add.add_shared_for_fixture(
        backend,
        &[1; 17],
        (None, depth),
        (&mut dst, 4),
        &mut scratch
    ));
    assert_eq!(dst, [165; 16]);

    let outer = InverseTransform2dOuter::resolve(0, 2, 2, false, false, depth, None).unwrap();
    assert!(
        transform_oracle::outer(
            &InverseTransform2dOuter {
                log2_width: 63,
                ..outer
            },
            &[1]
        )
        .is_err()
    );

    let params = DequantBlockParams {
        dc_quant: 192,
        ac_quant: 224,
        tx_width: 0,
        tx_height: 4,
        dq_denom: 4,
        bit_depth: depth,
        qm: Some(QmDequant {
            seg_level: 0,
            plane_is_chroma: false,
            qm_offset: 0,
            user: None,
        }),
    };
    assert!(transform_oracle::reference_dequantize(&params, &[1]).is_err());

    let secondary = SecondaryInverseTransform {
        w: 4,
        h: 4,
        n: 17,
        kernel: 0,
        sec_tx_type: 1,
        primary_scan_class: TransformClass::TwoD,
        transpose: false,
        bit_depth: depth,
    };
    let mut coefficients = [7; 16];
    assert!(
        transform_oracle::reference_secondary_transform(&mut coefficients, &secondary).is_err()
    );
    assert_eq!(coefficients, [7; 16]);
}
