// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use splot_tables::tables::quantizer::QUANTIZER_MATRIX;

const GUARD: i32 = i32::MIN;
type Selection = (SimdPolicy, ResolvedBackend);

pub(super) fn run(selection: Selection, depth: BitDepth, coefs: &[i32]) {
    let quant: Vec<_> = (0..1024).map(|i| i % 255 - 123).collect();
    let backend = selection.1.backend();
    for (w, h) in [(4usize, 4usize), (8, 8), (16, 16), (32, 32), (16, 8)] {
        let area = w * h;
        let (qw, qh) = if w == h { (8, 8) } else { (w, h) };
        let qm_offset =
            usize::try_from(QM_OFFSET[tx_size_index(w.ilog2(), h.ilog2()).unwrap()]).unwrap();
        for (matrix, qm) in [
            ("flat", None),
            (
                "builtin",
                Some(QmDequant {
                    seg_level: 0,
                    plane_is_chroma: false,
                    qm_offset,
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
                dc_quant: 192,
                ac_quant: 224,
                tx_width: w,
                tx_height: h,
                dq_denom: 4,
                bit_depth: depth,
                qm,
            };
            let source = [&quant[..area - 3]];
            run_case(selection, &params, matrix, source, None, |[out]| {
                dequantize_block_with(backend, black_box(&params), black_box(source[0]), out)
                    .unwrap()
            });
            if let Some(qm) = &mut params.qm {
                qm.plane_is_chroma = true;
            }
            let source = [&coefs[..area - 3], &coefs[1..area / 2]];
            let rotation = if w == h { CCTX_MTX[1] } else { CCTX_MTX[3] };
            run_case(selection, &params, matrix, source, Some(rotation), |out| {
                dequantize_cctx_pair_with(
                    backend,
                    black_box([&params; 2]),
                    black_box(source),
                    black_box(rotation),
                    out,
                )
                .unwrap()
            });
        }
    }
}

fn run_case<const N: usize>(
    (policy, resolved): Selection,
    params: &DequantBlockParams,
    matrix: &str,
    source: [&[i32]; N],
    rotation: Option<[i32; 2]>,
    mut run: impl FnMut([&mut [i32]; N]) -> usize,
) {
    let (w, h) = (params.tx_width, params.tx_height);
    let depth = params.bit_depth.bits();
    let operation = if rotation.is_some() {
        "cctx"
    } else {
        "dequant"
    };
    let label = format!("{operation}/{depth}/{w}x{h}/{matrix}");
    if !selected_case(&label) {
        return;
    }
    let area = w * h;
    let mut dst = std::array::from_fn(|_| vec![GUARD; area + 2]);
    let counts = source.map(<[i32]>::len);
    let rotation_json = rotation.map_or_else(|| "null".to_owned(), |value| format!("{value:?}"));
    let weights: &[u8] = params.qm.as_ref().map_or(&[], |qm| match &qm.user {
        Some(user) => &user.values,
        None => qm.built_in_weights(area).unwrap(),
    });
    let isa = resolved.backend().kind().as_str();
    let implementation = format!("{operation}.i32x8.{isa}");
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &format!(
            r#"{{"version":1,"parity":true,"operation":"{operation}","bit_depth":{depth},"shape":[{w},{h}],"matrix":"{matrix}","dc_quant":{},"ac_quant":{},"dq_denom":{},"rotation":{rotation_json},"source_counts":{counts:?},"destination_length":{area},"destination_offset":1,"guard":{GUARD},"seed":{SAMPLE_SEED},"timed_work":"overwrite-coded-prefix"}}"#,
            params.dc_quant, params.ac_quant, params.dq_denom,
        ),
        input_fingerprint: fingerprint(
            source
                .into_iter()
                .flatten()
                .chain(dst.iter().flatten())
                .flat_map(|v| v.to_le_bytes())
                .chain(weights.iter().copied()),
        ),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: &implementation,
        source: if isa == "fallback" {
            KernelSource::Scalar
        } else {
            KernelSource::GenericSimd(isa)
        },
        production_dispatch: true,
    };
    checked_case(
        &label,
        &fixture,
        &mut dst,
        |dst| run(dst.each_mut().map(|plane| &mut plane[1..=area])),
        |dst, written| {
            let coded = counts.into_iter().max().unwrap().next_multiple_of(w);
            assert_eq!(written, coded, "{label}: written prefix");
            let mut want = std::array::from_fn::<_, N, _>(|_| vec![GUARD; area + 2]);
            for i in 0..coded {
                let mut expected = source
                    .map(|plane| oracle_dequantize(params, i, plane.get(i).copied().unwrap_or(0)));
                if let Some([cos, sin]) = rotation {
                    let [u, v] = [expected[0], expected[1]];
                    let rotate = |sum: i32| (sum.abs() + 128) / 256 * sum.signum();
                    let bound = 1 << (7 + depth);
                    expected[0] = rotate(u * cos - v * sin).clamp(-bound, bound - 1);
                    expected[1] = rotate(u * sin + v * cos).clamp(-bound, bound - 1);
                }
                for (plane, sample) in want.iter_mut().zip(expected) {
                    plane[i + 1] = sample;
                }
            }
            for (plane, (actual, expected)) in dst.iter().zip(want).enumerate() {
                for (i, (&a, b)) in actual.iter().zip(expected).enumerate() {
                    assert_eq!(a, b, "{label}, plane {plane}, storage offset {i}");
                }
            }
        },
    );
}

fn oracle_dequantize(params: &DequantBlockParams, index: usize, coefficient: i32) -> i32 {
    let (width, height) = (params.tx_width, params.tx_height);
    let mut quant = u64::from(if index == 0 {
        params.dc_quant
    } else {
        params.ac_quant
    });
    if let Some(qm) = &params.qm {
        let weight = match &qm.user {
            Some(user) if width == height => {
                user.values[(index / width * 8 / height) * user.width + index % width * 8 / width]
            }
            Some(user) => user.values[index],
            None => {
                QUANTIZER_MATRIX[qm.seg_level][usize::from(qm.plane_is_chroma)]
                    [qm.qm_offset + index]
            }
        };
        quant = ((quant * u64::from(weight) + 16) / 32).min(u64::from(u32::MAX));
    }
    let product = (u64::from(coefficient.unsigned_abs()) * quant) % (1 << 24);
    let value = i32::try_from((product + 4) / 8 / u64::from(params.dq_denom)).unwrap();
    let bound = 1 << (7 + params.bit_depth.bits());
    (coefficient.signum() * value).clamp(-bound, bound - 1)
}
