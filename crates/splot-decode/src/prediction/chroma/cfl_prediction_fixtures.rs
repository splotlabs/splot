// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{CflBlockKernel, CflPairKernel, ReconSample, cfl_predict, cfl_predict_rows};
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use super::{cfl_predict_pair_u8, cfl_predict_pair_u16, cfl_predict_u8, cfl_predict_u16};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: u16 = 165;

fn check<T: ReconSample, const N: usize>(
    label: &str,
    fixture: &Fixture<'_>,
    mut outputs: [&mut [T]; N],
    reference: [&[u16]; N],
    mut run: impl FnMut([&mut [T]; N]),
) {
    checked_case(
        label,
        fixture,
        &mut outputs,
        |outputs| {
            run(outputs.each_mut().map(|output| {
                let len = output.len();
                &mut output[1..len - 1]
            }));
        },
        |outputs, ()| {
            for (got, want) in outputs.iter().zip(reference) {
                assert_eq!(got.len(), want.len());
                assert!(
                    got.iter()
                        .zip(want)
                        .all(|(sample, value)| sample.to_u16() == *value),
                    "Check CfL prediction and guards for {label}",
                );
            }
        },
    );
}

pub(super) fn run<T: ReconSample>((policy, resolved): (SimdPolicy, ResolvedBackend), max: i32) {
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let sample_type = T::TYPE_NAME;
    for (width, height, alpha_mode) in [
        (4, 4, ""),
        (8, 8, ""),
        (16, 16, ""),
        (32, 32, ""),
        (64, 64, ""),
        (4, 2, "/short"),
        (8, 4, "/wide-alpha"),
    ] {
        let alphas = if alpha_mode == "/wide-alpha" {
            [2301, -2733]
        } else {
            [61, -73]
        };
        let models = [
            [max / 2, alphas[0], max * 4, max],
            [max / 3, alphas[1], max * 4, max],
        ];
        let stride = width + 3;
        let luma: Vec<_> = (0..width * height)
            .map(|i| ((i * 197) as i32 % (8 * max)) as i16)
            .collect();
        let guard = T::try_from_u16(GUARD).unwrap();
        let len = stride * height + 2;
        let reference = models.map(|model| {
            let mut output = vec![GUARD; len];
            for (dst, src) in output[1..]
                .chunks_exact_mut(stride)
                .zip(luma.chunks_exact(width))
            {
                for (value, input) in dst[..width].iter_mut().zip(src) {
                    *value = cfl_predict(model, i32::from(*input)) as u16;
                }
            }
            output
        });
        let initial = reference.each_ref().map(|reference| {
            let mut output = vec![guard; len];
            for (dst, want) in output[1..]
                .chunks_exact_mut(stride)
                .zip(reference[1..].chunks_exact(stride))
            {
                for (value, &want) in dst[..width].iter_mut().zip(want) {
                    *value = T::try_from_u16(want ^ 1).unwrap();
                }
            }
            output
        });
        let shape = format!("{width}x{height}{alpha_mode}");
        let layout = format!(
            r#""shape":[{width},{height}],"sample_bytes":{},"luma_stride":{width},"destination_stride":{stride},"destination_offset":1,"destination_len":{len},"destination_state":"overwrite-only","timed_work":"bound-kernel","guard":{GUARD},"bit_depth":{}"#,
            size_of::<T>(),
            (max as u32).count_ones()
        );
        let selected = CflBlockKernel::select::<T>(backend, models[0], luma.len());
        let workload = format!("cfl/single/{max}/{shape}");
        let descriptor = format!(
            r#"{{"version":1,"operation":"cfl-single","parity":true,{layout},"model":{:?}}}"#,
            models[0]
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(luma.iter().flat_map(|x| x.to_le_bytes())),
        );
        let single = |label: &str, kernel| {
            let (kind, source) = match kernel {
                CflBlockKernel::Rows(level) => {
                    ("rows", KernelSource::generic(level.kind().as_str()))
                }
                #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
                CflBlockKernel::Native(_) => ("native", KernelSource::NativeSimd(isa)),
            };
            let implementation = format!("cfl.single.{sample_type}.{kind}.{isa}");
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor,
                input_fingerprint,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: &implementation,
                source,
                production_dispatch: false,
            };
            let mut output = initial[0].clone();
            let want: [&[u16]; 1] = [&reference[0]];
            match kernel {
                CflBlockKernel::Rows(level) => splot_core::with_simd!(level, simd => {
                    if let Some(out) = T::u16_slice_mut(&mut output) {
                        check(label, &fixture, [out], want, |[out]| {
                            cfl_predict_rows(simd, models[0], &luma, width, out, stride);
                        });
                    } else {
                        let out = T::u8_slice_mut(&mut output).unwrap();
                        check(label, &fixture, [out], want, |[out]| {
                            cfl_predict_rows(simd, models[0], &luma, width, out, stride);
                        });
                    }
                }),
                #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
                CflBlockKernel::Native(token) => {
                    if let Some(out) = T::u16_slice_mut(&mut output) {
                        check(label, &fixture, [out], want, |[out]| {
                            cfl_predict_u16(token, models[0], &luma, width, out, stride);
                        });
                    } else {
                        let out = T::u8_slice_mut(&mut output).unwrap();
                        check(label, &fixture, [out], want, |[out]| {
                            cfl_predict_u8(token, models[0], &luma, width, out, stride);
                        });
                    }
                }
            }
        };
        single(&workload, selected);
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        if matches!(selected, CflBlockKernel::Native(_)) {
            single(&format!("{workload}/rows"), CflBlockKernel::Rows(backend));
        }

        let selected = CflPairKernel::select::<T>(
            backend,
            models,
            luma.len(),
            width,
            luma.len() / width.max(1),
            [(len - 2, stride); 2],
        );
        let workload = format!("cfl/pair/{max}/{shape}");
        let descriptor = format!(
            r#"{{"version":1,"operation":"cfl-pair","parity":true,{layout},"models":{models:?}}}"#
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(luma.iter().flat_map(|x| x.to_le_bytes())),
        );
        let pair = |label: &str, kernel| {
            let (kind, source) = match kernel {
                CflPairKernel::Blocks(_) => ("two-blocks", KernelSource::Composite),
                #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
                CflPairKernel::Native(_) => ("native", KernelSource::NativeSimd(isa)),
            };
            let implementation = format!("cfl.pair.{sample_type}.{kind}.{isa}");
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &descriptor,
                input_fingerprint,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: &implementation,
                source,
                production_dispatch: false,
            };
            let [mut u, mut v] = initial.clone();
            let want = reference.each_ref().map(Vec::as_slice);
            match kernel {
                CflPairKernel::Blocks(level) => {
                    let [u_kernel, v_kernel] =
                        models.map(|model| CflBlockKernel::select::<T>(level, model, luma.len()));
                    check(label, &fixture, [&mut u, &mut v], want, |[u, v]| {
                        u_kernel
                            .apply(
                                models[0],
                                &luma,
                                width,
                                luma.len() / width.max(1),
                                u,
                                stride,
                            )
                            .unwrap();
                        v_kernel
                            .apply(
                                models[1],
                                &luma,
                                width,
                                luma.len() / width.max(1),
                                v,
                                stride,
                            )
                            .unwrap();
                    });
                }
                #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
                CflPairKernel::Native(token) => {
                    if let (Some(u), Some(v)) = (T::u16_slice_mut(&mut u), T::u16_slice_mut(&mut v))
                    {
                        check(label, &fixture, [u, v], want, |out| {
                            cfl_predict_pair_u16(token, models, &luma, width, out, [stride; 2]);
                        });
                    } else {
                        let outputs = [&mut u, &mut v].map(|out| T::u8_slice_mut(out).unwrap());
                        check(label, &fixture, outputs, want, |out| {
                            cfl_predict_pair_u8(token, models, &luma, width, out, [stride; 2]);
                        });
                    }
                }
            }
        };
        pair(&workload, selected);
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        if matches!(selected, CflPairKernel::Native(_)) {
            pair(
                &format!("{workload}/two-blocks"),
                CflPairKernel::Blocks(backend),
            );
        }
    }
}
