// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::BitDepth;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::warp_prediction::{interior_warp_source_origin, project_section_center, setup_shear};
use std::hint::black_box;

#[path = "../../../tests/support/warp_oracle.rs"]
mod oracle;

const LABEL: &str = "warp/8/sheared/compound/direct-interior";
const MODEL: [i32; 6] = [20_480, 12_288, 66_236, -900, 1100, 64_936];

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_warp_section() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    #[cfg(target_arch = "aarch64")]
    let Some(token) = backend.neon_token() else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    let Some(token) = backend.avx2_token() else {
        return;
    };
    let params = WarpPredictBlockParams {
        warp_params: MODEL,
        block_x: 16,
        block_y: 16,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: 16_384,
        reference_scale_y: 16_384,
        first_x: 0,
        first_y: 0,
        last_x: 63,
        last_y: 63,
        bit_depth: BitDepth::Eight,
    };
    let samples: [u8; 64 * 64] = core::array::from_fn(|i| (93 * i + 71 * (i / 64)) as u8);
    let reference = PlaneSlice::from_contiguous(&samples, 64, 64).unwrap();
    let projected = project_section_center(&params).unwrap();
    let origin = interior_warp_source_origin(&reference, &params, &projected);
    let window = Window::resolve(&reference, origin, &projected, &params).unwrap();
    let Shear {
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
            #[cfg(target_arch = "x86_64")]
            use avx2::section;
            #[cfg(target_arch = "aarch64")]
            use neon::section;
            section(
                token,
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
