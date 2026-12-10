// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, fingerprint, measure_case, selected_case, verify_case};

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
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint,
            implementation: "unknown",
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

#[test]
fn workload_matrix_parity() {
    let selection = policy_and_backend();
    rectangular_motion::<u8>(selection, BitDepth::Eight, true);
    rectangular_motion::<u16>(selection, BitDepth::Ten, true);
}
