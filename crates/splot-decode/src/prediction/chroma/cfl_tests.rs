// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{DecodedFrameInfo, OutputIndex, PlaneRect, PlaneSize};

use super::*;
use crate::bitstream::tile_payload::LumaCoeffBlock;

fn interior() -> NeighbourAvailability {
    NeighbourAvailability::new(true, true, 0, 0)
}

fn workspace_of<T: ReconSample>(
    fmt: PixelFormat,
    bd: BitDepth,
    w: usize,
    h: usize,
) -> CurrentFrameWorkspace<T> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bd,
        fmt,
        PlaneSize::new(w, h).unwrap(),
        PlaneRect::new(0, 0, w, h).unwrap(),
    );
    CurrentFrameWorkspace::new(info.unwrap(), T::default()).unwrap()
}

fn zero_block() -> LumaCoeffBlock {
    LumaCoeffBlock::empty(0, false)
}

fn cfl_block(x: usize, y: usize, w: usize, h: usize, sb_mib: usize, bd: BitDepth) -> CflBlock {
    CflBlock::new(x, y, w.trailing_zeros(), h.trailing_zeros(), 0, sb_mib, bd).unwrap()
}

fn randomise<T: ReconSample>(frame: &mut CurrentFrameWorkspace<T>, st: &mut u64, max: usize) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let sz = frame.plane(plane).unwrap().storage_size();
        for y in 0..sz.height() {
            for x in 0..sz.width() {
                let s = if lcg(st).is_multiple_of(4) {
                    lcg(st) % (max + 1)
                } else {
                    (x * 3 + y * 5 + lcg(st) % 9) % (max + 1)
                };
                frame
                    .set_reconstructed_sample(plane, x, y, T::try_from_u16(s as u16).unwrap())
                    .unwrap();
            }
        }
    }
}

fn scalar_models<T: ReconSample>(
    edges: &CflLumaEdges,
    above: Option<&[T]>,
    left: Option<&[T]>,
    block: CflBlock,
    nbrs: NeighbourAvailability,
    derive: bool,
) -> (i32, (i32, i32)) {
    let (w, h) = (block.width, block.height);
    let step_of = |n: usize| if n > 32 { 2 } else { 1 };
    let sum_i16 = |e: &[i16]| {
        e.iter()
            .step_by(step_of(e.len()))
            .map(|&v| v as u32)
            .sum::<u32>()
    };
    let sum_t = |e: &[T]| {
        e.iter()
            .step_by(step_of(e.len()))
            .map(|v| u32::from(v.to_u16()))
            .sum::<u32>()
    };
    let (mut lsum, mut cnt) = (0, 0);
    if nbrs.has_above() && block.y > 0 {
        lsum += sum_i16(&edges.above[..w]);
        cnt += (w / step_of(w)) as u32;
    }
    if nbrs.has_left() && block.x > 0 {
        lsum += sum_i16(&edges.left[..h]);
        cnt += (h / step_of(h)) as u32;
    }
    let bits = block.bit_depth.bits();
    let avg = if cnt == 0 {
        8 << (bits - 1)
    } else {
        i32::from(approx_divide(lsum, cnt).unwrap().min((8 << bits) - 1))
    };
    let dc: T = splot_recon::predict_intra_dc_value_from_edge_sums(
        block.bit_depth,
        block.size,
        left.map(|l| sum_t(&l[..h])),
        above.map(|a| sum_t(&a[..w])),
    )
    .unwrap();
    let (na, nl) = if !derive {
        (0, 0)
    } else {
        match (nbrs.has_above(), nbrs.has_left()) {
            (true, true) if w > 2 * h => (8, 0),
            (true, true) if h > 2 * w => (0, 8),
            (true, true) => (4, 4),
            (a, l) => (if a { 8 } else { 0 }, if l { 8 } else { 0 }),
        }
    };
    let (na, nl, mut sx, mut sxx, mut sy, mut sxy) = (na.min(w), nl.min(h), 0, 0, 0, 0);
    for (num, len, luma, samples) in [(na, w, &edges.above, above), (nl, h, &edges.left, left)] {
        if num == 0 {
            continue;
        }
        let (samples, step) = (samples.unwrap(), len / num);
        for i in (step / 2..len).step_by(step) {
            let (x, y) = (i32::from(luma[i] >> 3), i32::from(samples[i].to_u16()));
            (sx, sxx, sy, sxy) = (sx + x, sxx + x * x, sy + y, sxy + x * y);
        }
    }
    let cnt = (na + nl) as i32;
    let alpha = if cnt > 0 {
        let (der, nor) = (sxx - sx * sx / cnt, sxy - sx * sy / cnt);
        if der != 0 && nor != 0 {
            i32::from(resolve_division(nor, der, CFL_DERIVED_ALPHA_SHIFT))
        } else {
            0
        }
    } else {
        0
    };
    (avg, (i32::from(dc.to_u16()), alpha))
}

fn check_cfl_predict_pair<T: ReconSample>(max: i32, st: &mut u64) {
    let (w, h) = ([4, 8, 16, 32][lcg(st) % 4], [4, 8, 16][lcg(st) % 3]);
    let strides = [w + lcg(st) % 5, w + lcg(st) % 5];
    let luma: Vec<_> = (0..w * h)
        .map(|_| (lcg(st) % (8 * max as usize + 1)) as i16)
        .collect();
    let models = [0, 1].map(|_| {
        [
            (lcg(st) % (max as usize + 1)) as i32,
            (lcg(st) % 5000) as i32 - 2500,
            (lcg(st) % (8 * max as usize + 1)) as i32,
            max,
        ]
    });
    let mut outs = strides.map(|s| vec![T::try_from_u16(7).unwrap(); s * h]);
    let [u, v] = &mut outs;
    crate::test_support::with_auto_backend!(backend => {
        cfl_predict_pair(backend, models, &luma, w, [(u.as_mut_slice(), strides[0]), (v.as_mut_slice(), strides[1])])
    }).unwrap();
    for ((out, m), s) in outs.iter().zip(models).zip(strides) {
        for (i, &got) in out.iter().enumerate() {
            let exp = if i % s < w {
                cfl_predict(m, i32::from(luma[(i / s) * w + i % s])) as u16
            } else {
                7
            };
            assert_eq!(got.to_u16(), exp, "{w}x{h} {m:?} at {i}");
        }
    }
}

#[test]
fn cfl_predict_pairs_gather_models_and_mhccp_match_oracle() {
    let mut st = 0x9a12;
    for _ in 0..160 {
        check_cfl_predict_pair::<u8>(255, &mut st);
        check_cfl_predict_pair::<u16>(255, &mut st);
        check_cfl_predict_pair::<u16>(1023, &mut st);
    }
    let blk = zero_block();
    let backend = crate::test_support::test_backend();
    for fmt in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let mut frame = workspace_of::<u8>(fmt, BitDepth::Eight, 64, 64);
        randomise(&mut frame, &mut st, 255);
        let mut scratch = crate::pipeline::general_intra::GeneralIntraReconScratch::default();
        for params in [
            CflParams::Explicit {
                alpha_u: 5,
                alpha_v: -7,
            },
            CflParams::DerivedAlpha,
            CflParams::Multi {
                direction: CflMultiDirection::Direct,
            },
            CflParams::Multi {
                direction: CflMultiDirection::Above,
            },
            CflParams::Multi {
                direction: CflMultiDirection::Left,
            },
        ] {
            for f in 0..3 {
                reconstruct_general_intra_chroma_cfl_pair_into(
                    backend,
                    &mut scratch,
                    &mut frame,
                    blk.view(&[]),
                    blk.view(&[]),
                    8,
                    8,
                    3,
                    3,
                    0,
                    params,
                    f,
                    16,
                    interior(),
                    interior(),
                    BitDepth::Eight,
                )
                .unwrap();
            }
        }
    }
    let mut f10 = workspace_of::<u16>(PixelFormat::Yuv420, BitDepth::Ten, 64, 64);
    randomise(&mut f10, &mut st, 1023);
    let mut s10 = crate::pipeline::general_intra::GeneralIntraReconScratch::default();
    reconstruct_general_intra_chroma_cfl_pair_into(
        backend,
        &mut s10,
        &mut f10,
        blk.view(&[]),
        blk.view(&[]),
        8,
        8,
        3,
        3,
        0,
        CflParams::DerivedAlpha,
        1,
        16,
        interior(),
        interior(),
        BitDepth::Ten,
    )
    .unwrap();

    let mut edges = CflLumaEdges::default();
    for (i, dst) in edges.above.iter_mut().chain(&mut edges.left).enumerate() {
        *dst = (8 * ((53 * i as u16 + 17) & 255)) as i16;
    }
    let line: [u8; 16] = core::array::from_fn(|i| ((7 + 37 * i) & 255) as u8);
    let block = cfl_block(8, 8, 16, 16, 16, BitDepth::Eight);
    let (want_avg, want_model) =
        scalar_models(&edges, Some(&line), Some(&line), block, interior(), true);
    assert_eq!(
        edges.average_q3(backend, block, interior()).unwrap(),
        want_avg
    );
    assert_eq!(
        edges
            .chroma_models(
                backend,
                Some([line.as_slice()]),
                Some([line.as_slice()]),
                block,
                interior(),
                true
            )
            .unwrap(),
        [want_model]
    );
}

mod prediction_fixtures {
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
                        got.iter().zip(want).all(|(s, v)| s.to_u16() == *v),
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
                        let [uk, vk] =
                            models.map(|m| CflBlockKernel::select::<T>(level, m, luma.len()));
                        check(label, &fixture, [&mut u, &mut v], want, |[u, v]| {
                            let h = luma.len() / width.max(1);
                            uk.apply(models[0], &luma, width, h, u, stride).unwrap();
                            vk.apply(models[1], &luma, width, h, v, stride).unwrap();
                        });
                    }
                    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
                    CflPairKernel::Native(token) => {
                        if let (Some(u), Some(v)) =
                            (T::u16_slice_mut(&mut u), T::u16_slice_mut(&mut v))
                        {
                            check(label, &fixture, [u, v], want, |out| {
                                cfl_predict_pair_u16(token, models, &luma, width, out, [stride; 2]);
                            });
                        } else {
                            let outputs = [&mut u, &mut v].map(|o| T::u8_slice_mut(o).unwrap());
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
}

mod gather_fixtures {
    use super::*;
    use crate::kernel_timing::{KernelSource, fingerprint};
    use crate::test_support::check_kernel;
    use splot_core::simd::{ResolvedBackend, SimdPolicy};

    const GUARD: i16 = -12345;

    pub(super) fn gather_cases<T: ReconSample + CflLaneSample>(depth: BitDepth) {
        let selection = crate::kernel_backend::policy_and_backend();
        for format in [
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
        ] {
            let mut frame = workspace_of::<T>(format, depth, 96, 96);
            randomise(&mut frame, &mut 1_234_567, usize::from(depth.max_sample()));
            for (x, y, width, height, suffix) in [
                (8, 8, 16, 16, ""),
                (8, 8, 4, 8, "/4x8-interior"),
                (8, 8, 8, 8, "/8x8-interior"),
                (0, 0, 4, 4, "/4x4-no-edges"),
                (8, 0, 8, 8, "/8x8-left"),
                (0, 8, 8, 8, "/8x8-above"),
                (28, 28, 8, 8, "/8x8-periodic-clamp"),
                (44, 44, 8, 8, "/8x8-frame-clamp"),
            ] {
                if format != PixelFormat::Yuv420 && !suffix.is_empty() {
                    continue;
                }
                let block = cfl_block(x, y, width, height, 16, depth);
                for filter in 0..3 {
                    match (format, filter) {
                        (PixelFormat::Yuv420, 0) => {
                            gather::<T, 0>(selection, &frame, block, filter, suffix);
                        }
                        (PixelFormat::Yuv420, 1) => {
                            gather::<T, 1>(selection, &frame, block, filter, suffix);
                        }
                        (PixelFormat::Yuv420, 2) => {
                            gather::<T, 2>(selection, &frame, block, filter, suffix);
                        }
                        _ => gather::<T, RUNTIME_WEIGHTS>(selection, &frame, block, filter, suffix),
                    }
                }
            }
        }
    }

    fn gather<T: ReconSample + CflLaneSample, const F: usize>(
        (_, resolved): (SimdPolicy, ResolvedBackend),
        frame: &CurrentFrameWorkspace<T>,
        block: CflBlock,
        filter: usize,
        suffix: &str,
    ) {
        let CflBlock {
            x,
            y,
            width,
            height,
            bit_depth,
            ..
        } = block;
        let format = frame.info().pixel_format();
        let label = format!("cfl/luma/{bit_depth:?}/{format:?}/filter{filter}{suffix}");
        if !crate::kernel_timing::selected_case(&label) {
            return;
        }
        let plane = frame.plane(PlaneId::Y).unwrap();
        let input = plane.samples();
        let luma = CflLuma::<T, F>::new(frame, input, filter).unwrap();
        let (above, left) = (y > 0, x > 0);
        let neighbours = NeighbourAvailability::new(above, left, 0, 0);
        let coeffs = zero_block();
        let planes = [(PlaneId::U, coeffs.view(&[]), neighbours)];
        let len = width * (height + 1) + 8;
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cfl-luma-gather","timed_work":"gather-pipeline","pixel_format":"{format:?}","filter":{filter},"bit_depth":{},"sample_bytes":{},"source_shape":[{},{}],"source_stride":{},"coordinates":[{x},{y}],"shape":[{width},{height}],"above":{above},"left":{left},"scratch_len":{len},"guard":{GUARD},"sb_mib":{}}}"#,
            bit_depth.bits(),
            size_of::<T>(),
            plane.storage_size().width(),
            plane.storage_size().height(),
            plane.stride_samples(),
            block.sb_mib,
        );
        let backend = resolved.backend();
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(input.iter().flat_map(|x| x.to_u16().to_le_bytes())),
        );
        let mut state = (
            CflLumaEdges {
                above: [GUARD; MAX_CFL_AXIS],
                left: [GUARD; MAX_CFL_AXIS],
            },
            vec![GUARD; len],
        );
        splot_core::with_simd!(backend, simd => {
            check_kernel(
                &label, &descriptor, input_fingerprint, ("cfl.gather-pipeline", KernelSource::Composite, true), &mut state,
                |(edges, scratch)| edges.gather(backend, simd, &luma, &planes, block, scratch).unwrap(),
                |(edges, scratch), start| check_gather(&label, frame, (block, filter), edges, scratch, start),
            );
        });
    }

    fn check_gather<T: ReconSample>(
        label: &str,
        frame: &CurrentFrameWorkspace<T>,
        (block, filter): (CflBlock, usize),
        edges: &CflLumaEdges,
        ac: &[i16],
        start: usize,
    ) {
        let CflBlock {
            x,
            y,
            width,
            height,
            sb_mib,
            ..
        } = block;
        let format = frame.info().pixel_format();
        let plane = frame.plane(PlaneId::Y).unwrap();
        let (sub_x, sub_y) = (format.subsampling_x(), format.subsampling_y());
        let (max_x, max_y) = (
            plane.storage_size().width() - 1,
            plane.storage_size().height() - 1,
        );
        let weights = match format {
            PixelFormat::Yuv420 => CFL_FILTERS_420[filter],
            PixelFormat::Yuv422 => [[0; 3], CFL_FILTERS_422[filter], [0; 3]],
            _ => [[0; 3], [0, 8, 0], [0; 3]],
        };
        let coord = |v: usize, s: u8, m: usize| (v << s).min(m & !((1 << s) - 1));
        let sample = |cx, cy, clamp_x, clamp_y, min_y| -> i16 {
            let (lx, ly) = (coord(cx, sub_x, max_x), coord(cy, sub_y, max_y));
            let cols = [
                if clamp_x { lx } else { lx.saturating_sub(1) },
                lx,
                (lx + 1).min(max_x),
            ];
            let rows = [
                if clamp_y { ly } else { ly.saturating_sub(1) },
                ly,
                (ly + 1).min(max_y),
            ];
            rows.into_iter()
                .zip(weights)
                .map(|(r, ws)| {
                    let r = r.max(min_y).min(max_y);
                    cols.into_iter()
                        .zip(ws)
                        .map(|(c, w)| {
                            i32::from(plane.samples()[r * plane.stride_samples() + c].to_u16()) * w
                        })
                        .sum::<i32>()
                })
                .sum::<i32>() as i16
        };
        assert!(
            start == 0 || (start == width && y > 0),
            "{label} offset {start}"
        );
        let (mut above, mut left) = ([GUARD; MAX_CFL_AXIS], [GUARD; MAX_CFL_AXIS]);
        if y > 0 {
            let sb_h = sb_mib * 4;
            let min_y = (((y << sub_y) / sb_h) * sb_h).saturating_sub(1);
            for (c, v) in above[..width].iter_mut().enumerate() {
                *v = sample(x + c, y - 1, c == 0, false, min_y);
            }
        }
        for (r, actual) in ac[start..][..width * height]
            .chunks_exact(width)
            .enumerate()
        {
            let ly = coord(y + r, sub_y, max_y);
            for (c, &val) in actual.iter().enumerate() {
                let lx = coord(x + c, sub_x, max_x);
                assert_eq!(
                    val,
                    sample(
                        x + c,
                        y + r,
                        c == 0 || lx.is_multiple_of(64),
                        r == 0 || ly.is_multiple_of(64),
                        0
                    ),
                    "{label} luma ({c}, {r})"
                );
            }
            if x > 0 {
                left[r] = sample(x - 1, y + r, false, r == 0, 0);
            }
        }
        assert_eq!(edges.above, above, "{label} above edge");
        assert_eq!(edges.left, left, "{label} left edge");
        assert_eq!(ac[..start], above[..start], "{label} folded above");
        assert!(ac[start + width * height..].iter().all(|&s| s == GUARD));
    }

    pub(super) fn model_case<T: ReconSample>(depth: BitDepth) {
        let (_, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let mask = depth.max_sample();
        let line = |seed: u16| -> [T; 16] {
            core::array::from_fn(|i| T::try_from_u16((seed + 37 * i as u16) & mask).unwrap())
        };
        let (u, v) = (line(7), line(173));
        let mut edges = CflLumaEdges::default();
        for (i, dst) in edges.above.iter_mut().chain(&mut edges.left).enumerate() {
            *dst = (8 * ((53 * i as u16 + 17) & mask)) as i16;
        }
        let block = cfl_block(8, 8, 16, 16, 16, depth);
        let neighbours = interior();
        let planes = [u.as_slice(), v.as_slice()];
        let label = format!("cfl/implicit-alpha/{}/16x16", depth.bits());
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cfl-implicit-alpha","bit_depth":{},"shape":[16,16],"coordinates":[8,8],"chroma_edges_per_plane":[16,16],"luma_fractional_bits":3,"planes":2,"sample_bytes":{}}}"#,
            depth.bits(),
            size_of::<T>(),
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(
                    edges
                        .above
                        .iter()
                        .chain(&edges.left)
                        .flat_map(|x| x.to_le_bytes()),
                )
                .chain(u.iter().chain(&v).flat_map(|x| x.to_u16().to_le_bytes())),
        );
        let expected =
            planes.map(|p| scalar_models(&edges, Some(p), Some(p), block, neighbours, true).1);
        let initial = (edges.above, edges.left);
        check_kernel(
            &label,
            &descriptor,
            input_fingerprint,
            ("cfl.models.dc-and-alpha", KernelSource::Composite, true),
            &mut edges,
            |edges| {
                edges
                    .chroma_models(backend, Some(planes), Some(planes), block, neighbours, true)
                    .unwrap()
            },
            |edges, models| {
                assert_eq!(models, expected, "Check CfL DC and implicit alpha");
                assert_eq!((edges.above, edges.left), initial, "Check CfL source edges");
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_cfl() {
    let selection = crate::kernel_backend::policy_and_backend();
    prediction_fixtures::run::<u8>(selection, 255);
    prediction_fixtures::run::<u16>(selection, 1023);
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_luma() {
    gather_fixtures::gather_cases::<u8>(BitDepth::Eight);
    gather_fixtures::gather_cases::<u16>(BitDepth::Ten);
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_implicit_alpha() {
    gather_fixtures::model_case::<u8>(BitDepth::Eight);
    gather_fixtures::model_case::<u16>(BitDepth::Ten);
}
