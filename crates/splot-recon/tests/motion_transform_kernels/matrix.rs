// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case};

const GUARD: u16 = 165;
const ROTATING_BLOCKS: usize = 32;

struct MotionCase {
    name: &'static str,
    shape: [usize; 2],
    pitch: [usize; 2],
    offset: usize,
    x: i32,
    blocks: usize,
}

const MOTION_CASES: [MotionCase; 5] = [
    MotionCase {
        name: "horizontal-compact",
        shape: [4, 16],
        pitch: [16, 4],
        offset: 0,
        x: 0,
        blocks: 1,
    },
    MotionCase {
        name: "horizontal-frame1920",
        shape: [8, 32],
        pitch: [1920, 1920],
        offset: 0,
        x: 0,
        blocks: 1,
    },
    MotionCase {
        name: "horizontal-border-frame1984",
        shape: [8, 32],
        pitch: [1984, 1984],
        offset: 1,
        x: -1,
        blocks: 1,
    },
    MotionCase {
        name: "horizontal-border-frame1984-rotate32",
        shape: [8, 32],
        pitch: [1984, 1984],
        offset: 1,
        x: -1,
        blocks: ROTATING_BLOCKS,
    },
    MotionCase {
        name: "horizontal-frame1984",
        shape: [64, 64],
        pitch: [1984, 1984],
        offset: 1,
        x: 0,
        blocks: 1,
    },
];

fn rectangular_motion<T: ReconSample>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
    check_only: bool,
) {
    let guard = T::try_from_u16(GUARD).unwrap();
    for case in &MOTION_CASES {
        let MotionCase {
            name,
            shape: [w, h],
            pitch: [src_pitch, dst_pitch],
            offset,
            x,
            blocks,
        } = *case;
        let label = format!("subpel/{}/{w}x{h}/{name}", depth.bits());
        if !check_only && !selected_case(&label) {
            continue;
        }
        let (src_w, src_h) = (w + 1, h + 2);
        let src_len = offset + src_pitch * src_h;
        let dst_len = offset + dst_pitch * h + 1;
        let mut state = SAMPLE_SEED;
        let mut inputs = Vec::<PlaneBuf<T>>::with_capacity(blocks);
        let mut outputs = Vec::<PlaneBuf<T>>::with_capacity(blocks);
        for _ in 0..blocks {
            let mut input = plane_buf();
            input.resize(src_len, guard);
            for row in input[offset..].chunks_exact_mut(src_pitch) {
                for value in &mut row[..src_w] {
                    *value = super::sample(&mut state, depth);
                }
            }
            inputs.push(input);
            let mut output = plane_buf();
            output.resize(dst_len, guard);
            outputs.push(output);
        }
        let views: Vec<_> = inputs
            .iter()
            .map(|src| PlaneSlice::from_strided(&src[offset..], src_pitch, src_w, src_h).unwrap())
            .collect();
        let params = SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            w,
            h,
            start_x: x * 1024 + 512,
            start_y: 1024,
            step_x: 1024,
            step_y: 1024,
            first_x: 0,
            first_y: 0,
            last_x: src_w as i32 - 1,
            last_y: src_h as i32 - 1,
            bit_depth: depth,
        };
        let run = |view: &PlaneSlice<'_, T>, out: &mut [T]| {
            let result = subpel_predict_block_strided_into_with(
                resolved.backend(),
                black_box(view),
                black_box(&params),
                black_box(&mut out[offset..]),
                dst_pitch,
            );
            black_box(out);
            result
        };
        let bytes = size_of::<T>();
        let access_cols = if x < 0 { w } else { w + 1 };
        let mode = if blocks == 1 { "repeated" } else { "rotating" };
        let descriptor = format!(
            r#"{{"version":1,"operation":"subpel-put","bit_depth":{},"shape":[{w},{h}],
            "strides":[{src_pitch},{dst_pitch}],"offsets":[{offset},{offset}],"units":"samples",
            "buffer_alignment_bytes":{PLANE_ALIGNMENT},"sample_bytes":{bytes},
            "pattern":"lcg","seed":{SAMPLE_SEED},"guard":{GUARD},"reference_shape":[{src_w},{src_h}],
            "filter":"bilinear","start_q10":[{},1024],"step_q10":[1024,1024],
            "horizontal_halo_samples":1,"edge":"clamp","mutable_state":"overwrite",
            "cache_mode":"{mode}","blocks":{blocks},"blocks_per_call":1,"buffer_span_bytes":{},
            "logical_bytes_per_call":{},"working_set_bytes":{},"pixels_per_call":{},"parity":true}}"#,
            depth.bits(),
            params.start_x,
            (src_len + dst_len) * bytes * blocks,
            (access_cols + w) * h * bytes,
            (access_cols + w) * h * bytes * blocks,
            w * h
        )
        .replace('\n', "");
        let fingerprint = fingerprint(
            inputs
                .iter()
                .chain(&outputs)
                .flat_map(|block| block.iter().flat_map(|v| v.to_u16().to_le_bytes())),
        );
        let scope = if x < 0 { "clamped" } else { "interior" };
        let implementation = format!(
            "subpel.horizontal-bilinear-{scope}.{}.{}",
            T::TYPE_NAME,
            resolved.backend().kind()
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint,
            implementation: &implementation,
            source: KernelSource::Composite,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: true,
        };
        let mut verify = || {
            for ((input, view), output) in inputs.iter().zip(&views).zip(&mut outputs) {
                let mut expected = vec![GUARD; dst_len];
                for row in 0..h {
                    for col in 0..w {
                        let left = x + col as i32;
                        let base = offset + (row + 1) * src_pitch;
                        let a = input[base + left.max(0) as usize].to_u16();
                        let b = input[base + (left + 1).max(0) as usize].to_u16();
                        expected[offset + row * dst_pitch + col] = (a + b).div_ceil(2);
                    }
                }
                run(view, output).unwrap();
                check_samples(&label, output, &expected);
                output.fill(guard);
            }
        };
        if check_only {
            verify();
            continue;
        }
        if verify_case(&label, &fixture, verify) {
            continue;
        }
        let mut index = 0;
        measure_case(&label, Some(&fixture), || {
            let _ = black_box(run(&views[index], &mut outputs[index]));
            index = (index + 1) & (blocks - 1);
        });
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn rectangular_subpel() {
    let selection = policy_and_backend();
    rectangular_motion::<u8>(selection, BitDepth::Eight, false);
    rectangular_motion::<u16>(selection, BitDepth::Ten, false);
}

pub(super) fn transform_adds<T: ReconSample>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
    w: usize,
    coefficients: &[i32],
    prediction: &[T],
    check_only: bool,
) {
    let backend = resolved.backend();
    let log = w.ilog2();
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
    let dct_cases = [
        ("restore-prediction", &[][..], true),
        ("add-dc", &coefficients[..1], false),
        ("add-prefix", &coefficients[..=w], false),
        ("add-dense", coefficients, false),
        ("add-sparse", &low_energy, false),
        ("add-zero", &[][..], false),
        ("add-saturation", &saturated, false),
        ("add-row-saturation", &row_saturated, false),
    ];
    let primary_types = [
        ("add-identity", 9, false),
        ("add-adst", 3, false),
        ("add-fdst", 6, false),
        ("add-ddtx", 3, true),
        ("add-fddt", 6, true),
    ];
    let cases = dct_cases
        .into_iter()
        .map(|(name, quant, copy)| (name, quant, copy, 0, false))
        .chain(
            primary_types
                .into_iter()
                .filter(|&(_, _, ddt)| w <= 16 && (!ddt || w != 4))
                .map(|(name, ty, ddt)| (name, coefficients, false, ty, ddt)),
        );
    for (name, quant, copy_only, ty, ddt) in cases {
        if matches!(name, "add-saturation" | "add-row-saturation")
            && (depth != BitDepth::Ten || w != 32)
        {
            continue;
        }
        let label = format!("transform/{}/{w}x{w}/{name}", depth.bits());
        if !check_only && !selected_case(&label) {
            continue;
        }
        let add = InverseTransformAdd::new(ty, log, log, ddt).unwrap();
        let params =
            InverseTransform2dOuter::resolve(ty, log, log, ddt, false, depth, None).unwrap();
        let transform = if ty == 0 {
            "dct-dct"
        } else {
            name.strip_prefix("add-").unwrap()
        };
        let reset_in_call = copy_only || !quant.is_empty();
        dst[..prediction.len()].copy_from_slice(prediction);
        let mut run = |dst: &mut [T]| {
            if reset_in_call {
                dst[..prediction.len()].copy_from_slice(black_box(prediction));
            }
            let added = copy_only
                || add.add_with(
                    backend,
                    black_box(quant),
                    (Some(flat), depth),
                    black_box(&mut *dst),
                    w,
                    &mut scratch,
                );
            black_box(dst);
            added
        };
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
            "seed":{SAMPLE_SEED},"guard":{GUARD},"pattern":"{name}","transform":"{transform}",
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
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint,
            implementation: if copy_only {
                "copy-only"
            } else {
                "transform.add-with"
            },
            source: if copy_only {
                KernelSource::Control
            } else {
                KernelSource::Composite
            },
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: !copy_only,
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
                transform_reference::add_samples(
                    &mut expected,
                    (0, w, w),
                    depth.max_sample(),
                    &residual::reference_outer(&params, &dequant),
                );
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
fn workload_matrix_parity() {
    let selection = policy_and_backend();
    rectangular_motion::<u8>(selection, BitDepth::Eight, true);
    rectangular_motion::<u16>(selection, BitDepth::Ten, true);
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
