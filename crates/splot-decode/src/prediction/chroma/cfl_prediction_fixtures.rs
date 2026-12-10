// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{CflBlockKernel, CflPairKernel, ReconSample, cfl_predict};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: u16 = 165;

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
            r#""shape":[{width},{height}],"sample_bytes":{},"luma_stride":{width},"destination_stride":{stride},"destination_offset":1,"destination_len":{len},"timed_work":"bound-kernel","guard":{GUARD},"bit_depth":{}"#,
            size_of::<T>(),
            (max as u32).count_ones()
        );
        let check = |got: &[T], want: &[u16]| {
            assert_eq!(got.len(), want.len());
            assert!(
                got.iter()
                    .zip(want)
                    .all(|(sample, value)| sample.to_u16() == *value)
            );
        };

        let selected = CflBlockKernel::select::<T>(backend, models[0], luma.len());
        let workload = format!("cfl/single/{max}/{shape}");
        let descriptor = format!(
            r#"{{"version":1,"operation":"cfl-single","parity":true,{layout},"model":{:?}}}"#,
            models[0]
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(luma.iter().flat_map(|x| x.to_le_bytes()))
                .chain(initial[0].iter().flat_map(|x| x.to_u16().to_le_bytes())),
        );
        let single = |label: &str, kernel| {
            let (kind, source) = match kernel {
                CflBlockKernel::Rows(_) => ("rows", KernelSource::GenericSimd(isa)),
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
            checked_case(
                label,
                &fixture,
                &mut initial[0].clone(),
                |output| {
                    kernel
                        .apply(models[0], &luma, width, &mut output[1..len - 1], stride)
                        .unwrap()
                },
                |output, ()| check(output, &reference[0]),
            );
        };
        single(&workload, selected);
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        if matches!(selected, CflBlockKernel::Native(_)) {
            single(&format!("{workload}/rows"), CflBlockKernel::Rows(backend));
        }

        let selected =
            CflPairKernel::select::<T>(backend, models, luma.len(), width, [(len - 2, stride); 2]);
        let workload = format!("cfl/pair/{max}/{shape}");
        let descriptor = format!(
            r#"{{"version":1,"operation":"cfl-pair","parity":true,{layout},"models":{models:?}}}"#
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(luma.iter().flat_map(|x| x.to_le_bytes()))
                .chain(
                    initial
                        .iter()
                        .flatten()
                        .flat_map(|x| x.to_u16().to_le_bytes()),
                ),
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
            checked_case(
                label,
                &fixture,
                &mut initial.clone(),
                |[u, v]| {
                    kernel
                        .apply(
                            models,
                            &luma,
                            width,
                            [(&mut u[1..len - 1], stride), (&mut v[1..len - 1], stride)],
                        )
                        .unwrap()
                },
                |output, ()| {
                    for (got, want) in output.iter().zip(&reference) {
                        check(got, want);
                    }
                },
            );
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
