// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case};

const GUARD: u16 = 165;
const ROTATING_BLOCKS: usize = 32;

type MotionCase = (&'static str, [usize; 2], [usize; 2], usize, [i32; 2], usize);
const MOTION_CASES: [MotionCase; 9] = [
    ("horizontal-compact", [4, 16], [16, 4], 0, [0, 1024], 1),
    (
        "horizontal-frame1920",
        [8, 32],
        [1920, 1920],
        0,
        [0, 1024],
        1,
    ),
    (
        "horizontal-border-frame1984",
        [8, 32],
        [1984, 1984],
        1,
        [-1, 1024],
        1,
    ),
    (
        "horizontal-border-frame1984-rotate32",
        [8, 32],
        [1984, 1984],
        1,
        [-1, 1024],
        ROTATING_BLOCKS,
    ),
    (
        "horizontal-frame1984",
        [64, 64],
        [1984, 1984],
        1,
        [0, 1024],
        1,
    ),
    ("horizontal-compact", [31, 7], [32, 31], 1, [0, 1024], 1),
    ("horizontal-compact", [64, 64], [65, 64], 1, [0, 1024], 1),
    ("scaled-compact", [31, 7], [32, 31], 1, [0, 823], 1),
    ("scaled-frame1984", [64, 64], [1984, 1984], 1, [0, 823], 1),
];

fn run_or_measure<S>(
    check_only: bool,
    (policy, resolved): (SimdPolicy, SimdBackend),
    (label, descriptor, input_fingerprint): (&str, &str, u64),
    (implementation, source, production_dispatch): (&str, KernelSource<'_>, bool),
    state: &mut S,
    mut verify: impl FnMut(&mut S),
    mut measure: impl FnMut(&mut S),
) {
    let fixture = Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        implementation,
        source,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        production_dispatch,
    };
    if check_only {
        verify(state);
    } else if !verify_case(label, &fixture, || verify(state)) {
        measure_case(label, &fixture, || measure(state));
    }
}

fn rectangular_motion<T: ReconSample>(
    (policy, resolved): (SimdPolicy, SimdBackend),
    depth: BitDepth,
    check_only: bool,
) {
    let guard = T::try_from_u16(GUARD).unwrap();
    for &(name, [w, h], [src_pitch, dst_pitch], offset, [x, step_x], blocks) in &MOTION_CASES {
        let label = format!("subpel/{}/{w}x{h}/{name}", depth.bits());
        if !check_only && !selected_case(&label) {
            continue;
        }
        let (src_w, src_h) = (w + 1, h + 2);
        let (src_len, dst_len) = (offset + src_pitch * src_h, offset + dst_pitch * h + 1);
        let mut state = SAMPLE_SEED;
        let (mut inputs, mut outputs) = (Vec::with_capacity(blocks), Vec::with_capacity(blocks));
        for _ in 0..blocks {
            let mut input: PlaneBuf<T> = plane_buf();
            input.resize(src_len, guard);
            for row in input[offset..].chunks_exact_mut(src_pitch) {
                row[..src_w].fill_with(|| super::sample(&mut state, depth));
            }
            inputs.push(input);
            let mut output: PlaneBuf<T> = plane_buf();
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
            step_x,
            step_y: 1024,
            first_x: 0,
            first_y: 0,
            last_x: src_w as i32 - 1,
            last_y: src_h as i32 - 1,
            bit_depth: depth,
        };
        let run = |view: &PlaneSlice<'_, T>, out: &mut [T]| {
            let res = subpel_predict_block_strided_into_with(
                resolved,
                black_box(view),
                black_box(&params),
                black_box(&mut out[offset..]),
                dst_pitch,
            );
            black_box(out);
            res
        };
        let bytes = size_of::<T>();
        let access_cols = ((params.start_x + (w as i32 - 1) * step_x) >> 10) as usize + 2;
        let mode = if blocks == 1 { "repeated" } else { "rotating" };
        let scope = if x < 0 { "clamped" } else { "interior" };
        let descriptor = format!(
            "{{\"version\":1,\"operation\":\"subpel-put\",\"bit_depth\":{},\"shape\":[{w},{h}],\
\"strides\":[{src_pitch},{dst_pitch}],\"offsets\":[{offset},{offset}],\"units\":\"samples\",\
\"buffer_alignment_bytes\":{PLANE_ALIGNMENT},\"sample_bytes\":{bytes},\
\"pattern\":\"lcg\",\"seed\":{SAMPLE_SEED},\"guard\":{GUARD},\"reference_shape\":[{src_w},{src_h}],\
\"filter\":\"bilinear\",\"start_q10\":[{},1024],\"step_q10\":[{step_x},1024],\
\"horizontal_halo_samples\":1,\"edge\":\"clamp\",\"mutable_state\":\"overwrite\",\
\"cache_mode\":\"{mode}\",\"blocks\":{blocks},\"blocks_per_call\":1,\"buffer_span_bytes\":{},\
\"logical_bytes_per_call\":{},\"working_set_bytes\":{},\"pixels_per_call\":{},\"parity\":true}}",
            depth.bits(),
            params.start_x,
            (src_len + dst_len) * bytes * blocks,
            (access_cols + w) * h * bytes,
            (access_cols + w) * h * bytes * blocks,
            w * h,
        );
        let fp = fingerprint(
            inputs
                .iter()
                .chain(&outputs)
                .flat_map(|b| b.iter().flat_map(|v| v.to_u16().to_le_bytes())),
        );
        let wide_min = if depth == BitDepth::Ten { 16 } else { 64 };
        #[cfg(target_arch = "x86_64")]
        let scaled_wide = w >= 16 && resolved.avx512_token().is_some();
        #[cfg(not(target_arch = "x86_64"))]
        let scaled_wide = false;
        let wide = if step_x == 1024 {
            w >= wide_min
        } else {
            scaled_wide
        };
        let ran = if wide {
            resolved
        } else {
            resolved.without_avx512()
        };
        let axis = if step_x == 1024 {
            "horizontal"
        } else {
            "scaled"
        };
        let imp = format!(
            "subpel.{axis}-bilinear-{scope}.{}.{}",
            T::TYPE_NAME,
            ran.kind()
        );
        let mut index = 0;
        run_or_measure(
            check_only,
            (policy, resolved),
            (&label, &descriptor, fp),
            (&imp, KernelSource::Composite, true),
            &mut outputs,
            |outputs| {
                for ((input, view), output) in inputs.iter().zip(&views).zip(outputs.iter_mut()) {
                    let mut expected = vec![GUARD; dst_len];
                    for row in 0..h {
                        let base = offset + (row + 1) * src_pitch;
                        for col in 0..w {
                            let pos = params.start_x + col as i32 * step_x;
                            let left = pos >> 10;
                            let phase = ((pos >> 6) & 15) as u16;
                            let s0 = input[base + left.max(0) as usize].to_u16();
                            let s1 = input[base + (left + 1).max(0) as usize].to_u16();
                            expected[offset + row * dst_pitch + col] =
                                (s0 * (16 - phase) + s1 * phase + 8) >> 4;
                        }
                    }
                    run(view, output).unwrap();
                    check_samples(&label, output, &expected);
                    output.fill(guard);
                }
            },
            |outputs| {
                let _ = black_box(run(&views[index], &mut outputs[index]));
                index = (index + 1) & (blocks - 1);
            },
        );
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
    (policy, resolved): (SimdPolicy, SimdBackend),
    depth: BitDepth,
    w: usize,
    coefficients: &[i32],
    prediction: &[T],
    check_only: bool,
) {
    let (backend, log, guard) = (resolved, w.ilog2(), T::try_from_u16(GUARD).unwrap());
    let (mut dst, mut scratch) = (vec![guard; prediction.len() + 1], [[0; 1024]; 2]);
    let flat = FlatDequant::new(192, 224, 4).unwrap();
    let (mut dc, mut low_energy) = (vec![0; w], vec![0; 2 * w]);
    (dc[0], low_energy[0], low_energy[1], low_energy[w]) = (coefficients[0], 8, -3, 4);
    let (saturated, row_saturated) = (
        vec![8192; coefficients.len()],
        vec![3500; coefficients.len()],
    );
    let cases = [
        ("restore-prediction", &[][..], true, 0, false),
        ("add-dc", &dc, false, 0, false),
        ("add-prefix", &coefficients[..2 * w], false, 0, false),
        ("add-dense", coefficients, false, 0, false),
        ("add-sparse", &low_energy, false, 0, false),
        ("add-zero", &[][..], false, 0, false),
        ("add-saturation", &saturated, false, 0, false),
        ("add-row-saturation", &row_saturated, false, 0, false),
        ("add-identity", coefficients, false, 9, false),
        ("add-adst", coefficients, false, 3, false),
        ("add-fdst", coefficients, false, 6, false),
        ("add-ddtx", coefficients, false, 3, true),
        ("add-fddt", coefficients, false, 6, true),
    ];
    for (name, quant, copy_only, ty, ddt) in cases {
        if (ty != 0 && (w > 16 || (ddt && w == 4)))
            || (matches!(name, "add-saturation" | "add-row-saturation")
                && (depth != BitDepth::Ten || w != 32))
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
        let (pixels, bytes) = (w * w, size_of::<T>());
        let (state, logical_bytes) = match (copy_only, reset_in_call) {
            (true, _) => ("copy-only", 2 * pixels * bytes),
            (_, true) => ("copy-before-add", 4 * pixels * bytes + size_of_val(quant)),
            _ => ("no-write-expected", 0),
        };
        let pixels_per_call = if reset_in_call {
            format!(r#""pixels_per_call":{pixels},"#)
        } else {
            String::new()
        };
        let descriptor = format!(
            "{{\"version\":1,\"operation\":\"inverse-transform-add\",\"bit_depth\":{},\"shape\":[{w},{w}],\
\"strides\":[{w}],\"offsets\":[0],\"units\":\"samples\",\"sample_bytes\":{bytes},\
\"seed\":{SAMPLE_SEED},\"guard\":{GUARD},\"pattern\":\"{name}\",\"transform\":\"{transform}\",\
\"dc_quant\":192,\"ac_quant\":224,\"dq_denom\":4,\"coefficient_count\":{},\
\"mutable_state\":\"{state}\",\"cache_mode\":\"repeated\",\"logical_bytes_per_call\":{logical_bytes},\
\"copy_control\":\"transform/{}/{w}x{w}/restore-prediction\",\"blocks_per_call\":1,\
{pixels_per_call}\"parity\":true}}",
            depth.bits(),
            quant.len(),
            depth.bits(),
        );
        let fp = fingerprint(
            quant.iter().flat_map(|v| v.to_le_bytes()).chain(
                prediction
                    .iter()
                    .chain(&dst)
                    .flat_map(|v| v.to_u16().to_le_bytes()),
            ),
        );
        let (imp, src) = if copy_only {
            ("copy-only", KernelSource::Control)
        } else {
            ("transform.add-with", KernelSource::Composite)
        };
        let mut st = (&mut dst, &mut run);
        run_or_measure(
            check_only,
            (policy, resolved),
            (&label, &descriptor, fp),
            (imp, src, !copy_only),
            &mut st,
            |(dst, run)| {
                let mut expected: Vec<_> = prediction.iter().map(|v| v.to_u16()).collect();
                expected.push(GUARD);
                if !quant.is_empty() {
                    let mut dequant: Vec<_> = quant
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| {
                            dequant_coefficient(v, if i == 0 { 192 } else { 224 }, 4, depth)
                        })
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
                        &reference_outer(&params, &dequant),
                    );
                }
                if reset_in_call {
                    dst[..prediction.len()].fill(guard);
                }
                for _ in 0..2 {
                    assert!(run(dst), "{label}");
                    check_samples(&label, dst, &expected);
                }
                dst[..prediction.len()].copy_from_slice(prediction);
            },
            |(dst, run)| {
                black_box(run(dst));
            },
        );
    }
}

#[test]
fn workload_matrix_parity() {
    let sel = policy_and_backend();
    rectangular_motion::<u8>(sel, BitDepth::Eight, true);
    rectangular_motion::<u16>(sel, BitDepth::Ten, true);
    transforms::<u8>(sel, BitDepth::Eight, true);
    transforms::<u16>(sel, BitDepth::Ten, true);
}
