// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, checked_case, fingerprint, selected_case};

const GUARD: i32 = i32::MIN;
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn run(
    selection: Selection,
    w: usize,
    h: usize,
    depth: BitDepth,
    quant: &[i32],
    coefs: &[i32],
) {
    let area = w * h;
    let (qw, qh) = if w == h { (8, 8) } else { (w, h) };
    let params = DequantBlockParams {
        dc_quant: 192,
        ac_quant: 224,
        tx_width: w,
        tx_height: h,
        dq_denom: 4,
        bit_depth: depth,
        qm: None,
    };
    for (name, qm) in [
        ("flat", None),
        (
            "builtin",
            Some(QmDequant {
                seg_level: 0,
                plane_is_chroma: false,
                qm_offset: usize::try_from(QM_OFFSET[tx_size_index(w.ilog2(), h.ilog2()).unwrap()])
                    .unwrap(),
                user: None,
            }),
        ),
        (
            "user",
            Some(QmDequant {
                seg_level: 0,
                plane_is_chroma: false,
                qm_offset: 0,
                user: Some(QmUserPlane {
                    width: qw,
                    height: qh,
                    values: (1..=qw * qh).map(|i| u8::try_from(i).unwrap()).collect(),
                }),
            }),
        ),
    ] {
        let mut params = DequantBlockParams {
            qm,
            ..params.clone()
        };
        dequant_case(selection, &params, name, &quant[..area - 3]);
        if let Some(qm) = &mut params.qm {
            qm.plane_is_chroma = true;
        }
        cctx_case(
            selection,
            &params,
            name,
            [&coefs[..area - 3], &coefs[1..area / 2]],
            if w == h { 1 } else { 3 },
        );
    }
}

fn descriptor(
    params: &DequantBlockParams,
    matrix: &str,
    operation: &str,
    counts: &[usize],
    rotation: Option<usize>,
) -> String {
    let (w, h) = (params.tx_width, params.tx_height);
    let qm = params.qm.as_ref().map_or_else(
        || "null".to_owned(),
        |qm| {
            let user = qm.user.as_ref().map_or_else(
                || "null".to_owned(),
                |u| format!("[{},{}]", u.width, u.height),
            );
            format!(
                r#"{{"segment":{},"chroma":{},"offset":{},"user_shape":{user}}}"#,
                qm.seg_level, qm.plane_is_chroma, qm.qm_offset
            )
        },
    );
    let rotation = rotation.map_or_else(|| "null".to_owned(), |i| format!("{i}"));
    format!(
        concat!(
            "{{\"version\":1,\"operation\":\"{operation}\",\"bit_depth\":{},\"shape\":[{w},{h}],",
            "\"strides\":[{w}],\"offsets\":[1],\"units\":\"coefficients\",\"matrix\":\"{matrix}\",",
            "\"qm\":{qm},\"dc_quant\":{},\"ac_quant\":{},\"dq_denom\":{},\"rotation\":{rotation},",
            "\"seed\":{SAMPLE_SEED},\"coefficient_counts\":{counts:?},\"guard\":{GUARD},",
            "\"mutable_state\":\"overwrite-coded-prefix\",\"cache_mode\":\"repeated\",",
            "\"blocks_per_call\":1,\"coefficients_per_call\":{},\"parity\":true}}"
        ),
        params.bit_depth.bits(),
        params.dc_quant,
        params.ac_quant,
        params.dq_denom,
        counts.iter().copied().max().unwrap(),
        w = w,
        h = h,
        operation = operation,
        matrix = matrix,
        qm = qm,
        rotation = rotation,
        SAMPLE_SEED = SAMPLE_SEED,
        counts = counts,
        GUARD = GUARD
    )
}

fn weights(params: &DequantBlockParams) -> &[u8] {
    params
        .qm
        .as_ref()
        .and_then(|qm| qm.user.as_ref())
        .map_or(&[], |u| &u.values)
}

fn dequant_case(
    (policy, resolved): Selection,
    params: &DequantBlockParams,
    matrix: &str,
    quant: &[i32],
) {
    let (w, h) = (params.tx_width, params.tx_height);
    let label = format!("dequant/{}/{w}x{h}/{matrix}", params.bit_depth.bits());
    if !selected_case(&label) {
        return;
    }
    let backend = resolved.backend();
    let mut dst = vec![GUARD; w * h + 2];
    let desc = descriptor(params, matrix, "dequant", &[quant.len()], None);
    let implementation = format!("dequant.i32x8.{}", backend.kind().as_str());
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &desc,
        input_fingerprint: fingerprint(
            quant
                .iter()
                .chain(&dst)
                .flat_map(|v| v.to_le_bytes())
                .chain(weights(params).iter().copied()),
        ),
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
            dequantize_block_with(
                backend,
                black_box(params),
                black_box(quant),
                black_box(&mut dst[1..=w * h]),
            )
            .unwrap()
        },
        |dst, written| {
            let coded = quant.len().next_multiple_of(w);
            assert_eq!(written, coded, "{label}: written prefix");
            let mut reference = transform_oracle::reference_dequantize(params, quant).unwrap();
            reference.resize(coded, 0);
            let mut want = vec![GUARD; dst.len()];
            want[1..=coded].copy_from_slice(&reference);
            transform::check_coefficients(&label, dst, &want);
        },
    );
}

fn cctx_case(
    (policy, resolved): Selection,
    params: &DequantBlockParams,
    matrix: &str,
    quant: [&[i32]; 2],
    rotation: usize,
) {
    let (w, h) = (params.tx_width, params.tx_height);
    let label = format!("cctx/{}/{w}x{h}/{matrix}", params.bit_depth.bits());
    if !selected_case(&label) {
        return;
    }
    let backend = resolved.backend();
    let mut dst = [vec![GUARD; w * h + 2], vec![GUARD; w * h + 2]];
    let desc = descriptor(
        params,
        matrix,
        "cctx-dequant",
        &quant.map(<[i32]>::len),
        Some(rotation),
    );
    let implementation = format!("cctx.i32x8.{}", backend.kind().as_str());
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &desc,
        input_fingerprint: fingerprint(
            quant
                .into_iter()
                .flatten()
                .chain(dst.iter().flatten())
                .flat_map(|v| v.to_le_bytes())
                .chain(weights(params).iter().copied()),
        ),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        production_dispatch: true,
    };
    let rotation = CCTX_MTX[rotation];
    checked_case(
        &label,
        &fixture,
        &mut dst,
        |[u, v]| {
            dequantize_cctx_pair_with(
                backend,
                black_box([params; 2]),
                black_box(quant),
                rotation,
                black_box([&mut u[1..=w * h], &mut v[1..=w * h]]),
            )
            .unwrap()
        },
        |dst, written| {
            let coded = quant[0].len().max(quant[1].len()).next_multiple_of(w);
            assert_eq!(written, coded, "{label}: written prefix");
            let [u, v] = quant.map(|plane| {
                let mut reference = transform_oracle::reference_dequantize(params, plane).unwrap();
                reference.resize(coded, 0);
                reference
            });
            let mut want = [vec![GUARD; w * h + 2], vec![GUARD; w * h + 2]];
            for (i, (u, v)) in u.into_iter().zip(v).enumerate() {
                [want[0][i + 1], want[1][i + 1]] =
                    transform_oracle::reference_cctx_pair(u, v, rotation, params.bit_depth);
            }
            for (fixed, expected) in dst.iter().zip(want) {
                transform::check_coefficients(&label, fixed, &expected);
            }
        },
    );
}
