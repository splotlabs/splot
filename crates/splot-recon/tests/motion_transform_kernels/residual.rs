// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

const GUARD: i32 = i32::MIN;
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn case(
    label: &str,
    (policy, resolved): Selection,
    params: &InverseTransform2dOuter,
    coefs: &[i32],
) {
    if !selected_case(label) {
        return;
    }
    let (w, h) = (1 << params.log2_width, 1 << params.log2_height);
    let backend = resolved.backend();
    let fixture = Fixture {
        workload_id: label,
        descriptor: &format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{w},{h}],"coefficient_count":{},"row":"{:?}","column":"{:?}","shifts":[{},{}],"lossless":{},"dpcm":"{:?}","destination_offset":1,"guard":{GUARD},"seed":{SAMPLE_SEED},"pixels_per_call":{}}}"#,
            params.bit_depth.bits(),
            coefs.len(),
            params.row_type,
            params.col_type,
            params.row_shift,
            params.col_shift,
            params.lossless,
            params.dpcm,
            w * h,
        ),
        input_fingerprint: fingerprint(coefs.iter().flat_map(|x| x.to_le_bytes())),
        implementation: "transform.outer",
        source: KernelSource::Composite,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        production_dispatch: true,
    };
    let mut dst = vec![GUARD; w * h + 2];
    let mut scratch = [0; 1024];
    checked_case(
        label,
        &fixture,
        &mut dst[..],
        |dst| {
            inverse_transform_2d_outer_with_scratch_and_backend(
                backend,
                black_box(params),
                black_box(coefs),
                &mut dst[1..=w * h],
                &mut scratch,
            )
            .unwrap();
        },
        |dst, ()| {
            let expected = reference_outer(params, coefs);
            assert_eq!([dst[0], dst[w * h + 1]], [GUARD; 2], "{label}: guards");
            for (i, (&a, b)) in dst[1..=w * h].iter().zip(expected).enumerate() {
                assert_eq!(a, b, "{label}, sample {i}");
            }
        },
    );
}

pub(super) fn reference_outer(params: &InverseTransform2dOuter, coefs: &[i32]) -> Vec<i32> {
    let (w, h) = (1usize << params.log2_width, 1usize << params.log2_height);
    let (aw, ah) = (w.min(32), h.min(32));
    let mut adjusted = vec![0; aw * ah];
    if params.lossless && params.plane_tx_type_is_idtx {
        let down = 3 - u32::from(aw * ah > 256);
        for (out, &c) in adjusted.iter_mut().zip(coefs) {
            *out = c >> down;
        }
    } else {
        let inner = InverseTransform2d {
            log2_width: params.log2_width,
            log2_height: params.log2_height,
            lossless: params.lossless,
            row_type: params.row_type,
            col_type: params.col_type,
            row_shift: params.row_shift,
            col_shift: params.col_shift,
            bit_depth: params.bit_depth,
        };
        transform_reference::reference_transform_2d(&inner, coefs, &mut adjusted);
    }
    for i in 0..adjusted.len() {
        match params.dpcm {
            Some(DpcmDirection::Horizontal) if i % aw != 0 => {
                adjusted[i] = adjusted[i].wrapping_add(adjusted[i - 1]);
            }
            Some(DpcmDirection::Vertical) if i >= aw => {
                adjusted[i] = adjusted[i].wrapping_add(adjusted[i - aw]);
            }
            _ => {}
        }
    }
    (0..w * h)
        .map(|i| adjusted[(i / w * ah / h) * aw + (i % w * aw / w)])
        .collect()
}
