// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::BitDepth;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::warp_prediction::{
    INTER_ROUND1_NON_COMPOUND, interior_warp_source_origin, oracle, project_section_center,
    setup_shear,
};
use std::hint::black_box;

#[cfg(target_arch = "x86_64")]
use avx2 as native;
#[cfg(target_arch = "aarch64")]
use neon as native;

const LABEL: &str = "warp/8/sheared/compound/direct-interior";
const MODEL: [i32; 6] = [20_480, 12_288, 66_236, -900, 1100, 64_936];

fn params(block_x: i32, block_y: i32) -> WarpPredictBlockParams {
    WarpPredictBlockParams {
        warp_params: MODEL,
        block_x,
        block_y,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: 16_384,
        reference_scale_y: 16_384,
        first_x: 0,
        first_y: 0,
        last_x: 63,
        last_y: 63,
        bit_depth: BitDepth::Eight,
    }
}

fn source() -> [u8; 64 * 64] {
    core::array::from_fn(|i| (93 * i + 71 * (i / 64)) as u8)
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_warp_section() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    #[cfg(target_arch = "aarch64")]
    let token = backend.token();
    #[cfg(target_arch = "x86_64")]
    let Some(token) = backend.avx2_token() else {
        return;
    };
    let params = params(16, 16);
    let samples = source();
    let reference = PlaneSlice::from_contiguous(&samples, 64, 64).unwrap();
    let projected = project_section_center(&params).unwrap();
    let origin = interior_warp_source_origin(&reference, &params, &projected);
    let window = Window::resolve(&reference, origin, &projected, &params).unwrap();
    let WarpShear {
        alpha,
        beta,
        gamma,
        delta,
    } = setup_shear(MODEL).unwrap();
    let shear = [alpha, beta, gamma, delta];
    let phases = [projected.sx4, projected.sy4];
    let isa = backend.kind().as_str();
    let fixture = Fixture {
        workload_id: LABEL,
        descriptor: &format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[8,8],"source_shape":[64,64],"source_stride":64,"position":[16,16],"clip":[0,0,63,63],"model":{MODEL:?},"round_after_vertical":7,"pixels_per_call":64}}"#
        ),
        input_fingerprint: fingerprint(samples),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &format!("warp.byte-section.interior.{isa}"),
        source: KernelSource::NativeSimd(isa),
        production_dispatch: false,
    };
    checked_case(
        LABEL,
        &fixture,
        &mut (),
        |()| {
            native::section(
                token,
                #[cfg(target_arch = "aarch64")]
                backend,
                black_box(&window),
                black_box(shear),
                black_box(phases),
                7,
            )
        },
        |(), output| {
            assert_eq!(
                output.as_flattened(),
                &oracle::section(&reference, &params, 7)
            );
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_warp_put_row() {
    const STRIDE: usize = 19;
    const GUARD: u8 = 0xa5;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    #[cfg(target_arch = "aarch64")]
    let token = backend.token();
    #[cfg(target_arch = "x86_64")]
    let Some(token) = backend.avx2_token() else {
        return;
    };

    let samples = source();
    let reference = PlaneSlice::from_contiguous(&samples, 64, 64).unwrap();
    let WarpShear {
        alpha,
        beta,
        gamma,
        delta,
    } = setup_shear(MODEL).unwrap();
    let shear = [alpha, beta, gamma, delta];
    let isa = backend.kind().as_str();
    let implementation = format!("warp.byte-put-row.{isa}");
    for (name, x, mask) in [("interior", 16, 3u64), ("border-prefix", 0, 2)] {
        let params = params(x, 16);
        let projection = RowProjection::new(&reference, &params);
        let placed = (&projection, shear, 2, STRIDE);
        let label = format!("warp/8/sheared/put-row/{name}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[16,8],"source_shape":[64,64],"source_stride":64,"destination_stride":{STRIDE},"destination_offset":1,"output_guard":{GUARD},"position":[{x},16],"clip":[0,0,63,63],"model":{MODEL:?},"round_after_vertical":{INTER_ROUND1_NON_COMPOUND},"written_mask":{mask},"pixels_per_call":{}}}"#,
            64 * mask.count_ones()
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(samples),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: &implementation,
            source: KernelSource::NativeSimd(isa),
            production_dispatch: false,
        };
        let mut output = [GUARD; 8 * STRIDE + 2];
        let mut expected = output;
        for section in 0..2 {
            if mask & (1 << section) == 0 {
                continue;
            }
            let section_params = WarpPredictBlockParams {
                block_x: x + 8 * section as i32,
                ..params
            };
            let pixels = oracle::section(&reference, &section_params, INTER_ROUND1_NON_COMPOUND);
            for (at, &pixel) in pixels.iter().enumerate() {
                let index = 1 + (at / 8) * STRIDE + 8 * section + at % 8;
                expected[index] = pixel.clamp(0, 255) as u8;
                output[index] = expected[index] ^ 1;
            }
        }
        checked_case(
            &label,
            &fixture,
            &mut output,
            |output| {
                native::put_row(
                    token,
                    #[cfg(target_arch = "aarch64")]
                    backend,
                    black_box(&reference),
                    placed,
                    &mut output[1..],
                )
            },
            |output, written| {
                assert_eq!(written, mask);
                assert_eq!(output, &expected);
            },
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_avx2_clipped_byte_warp_section() {
    const CLIPPED: &str = "warp/8/sheared/compound/direct-clipped";
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let Some(token) = resolved.avx2_token() else {
        return;
    };
    let params = params(0, 0);
    let samples = source();
    let reference = PlaneSlice::from_contiguous(&samples, 64, 64).unwrap();
    let projected = project_section_center(&params).unwrap();
    let origin = interior_warp_source_origin(&reference, &params, &projected);
    assert!(Window::resolve(&reference, origin, &projected, &params).is_none());
    let WarpShear {
        alpha,
        beta,
        gamma,
        delta,
    } = setup_shear(MODEL).unwrap();
    let shear = [alpha, beta, gamma, delta];
    let phases = [projected.sx4, projected.sy4];
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[8,8],"source_shape":[64,64],"source_stride":64,"position":[0,0],"clip":[0,0,63,63],"model":{MODEL:?},"round_after_vertical":7,"pixels_per_call":64}}"#
    );
    let fixture = Fixture {
        workload_id: CLIPPED,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(samples),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "warp.byte-section.clipped.avx2",
        source: KernelSource::NativeSimd("avx2"),
        production_dispatch: false,
    };
    checked_case(
        CLIPPED,
        &fixture,
        &mut (),
        |()| {
            avx2::clipped(
                token,
                black_box(&reference),
                &params,
                &projected,
                shear,
                phases,
                7,
            )
        },
        |(), output| {
            assert_eq!(
                output.unwrap().as_flattened(),
                &oracle::section(&reference, &params, 7)
            );
        },
    );
}
