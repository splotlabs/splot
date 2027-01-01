// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    DpcmDirection, InverseTransform1dType, InverseTransform2dDim, InverseTransform2dOuter,
    SecondaryInverseTransform, TransformClass, inverse_transform_2d_outer_with,
    secondary_transform_layout,
};

use super::super::{ForwardTransform2d, Quantizer, forward_lossless_4x4, samples, tcq};
use super::*;
use crate::encoder_syntax::TCQ_STATES;

pub(super) fn register(depth: BitDepth, source: &[u16], prediction: &[u16], residual: &[i32]) {
    forward(depth, residual);
    let coefficients = &residual[..256];
    lossless(depth, source);
    ist(depth, coefficients);
    quantize(depth, coefficients);
    trellis(depth, source, prediction);
    fsc_magnitudes(depth, residual);
    tcq::register_trellis(depth, residual);
    residual_energy_f32(depth, residual);
    limited_energy(depth, residual);
    screen_energy(depth, residual);
    palette_loss(depth, source);
}

fn fsc_magnitudes(depth: BitDepth, residual: &[i32]) {
    use crate::kernels::rdoq::fsc::{SIDE, magnitude_grid};
    let backend = crate::test_simd_backend();
    for width in [4, 8, 16, 32] {
        for height in [4, 8, 16, 32] {
            let levels = &residual[..width * height];
            let case = Workload::new(
                depth,
                &format!("fsc_magnitudes/{width}x{height}"),
                "fsc-magnitudes",
                format_args!(r#""width":{width},"height":{height},"blocks_per_call":1"#),
                || fingerprint(levels.iter().copied().flat_map(i32::to_le_bytes)),
            );
            #[cfg(target_arch = "x86_64")]
            let wide =
                crate::kernels::rdoq::fsc::magnitude_token(backend, width, levels.len()).is_some();
            #[cfg(not(target_arch = "x86_64"))]
            let wide = false;
            let isa = if wide { "avx512" } else { encoder_isa() };
            case.entry(
                Implementation::new("encoder-fsc-magnitudes", KernelSource::generic(isa)),
                || [0u8; SIDE * SIDE],
                |grid| {
                    for (row, src) in grid
                        .chunks_exact_mut(width + 1)
                        .skip(1)
                        .zip(levels.chunks_exact(width))
                    {
                        for (cell, level) in row[1..].iter_mut().zip(src) {
                            *cell = level
                                .unsigned_abs()
                                .min(crate::encoder_syntax::FSC_MAX_LEVEL)
                                as u8;
                        }
                    }
                },
                |grid| magnitude_grid(backend, width, black_box(levels), grid),
            );
        }
    }
}

fn residual_energy_f32(depth: BitDepth, residual: &[i32]) {
    let backend = crate::test_simd_backend();
    for n in [16, 32, 64, 128, 256, 512, 1024, 2048, 4096] {
        let values = &residual[..n];
        let case = Workload::new(
            depth,
            &format!("residual_energy_f32/{n}"),
            "residual-energy-f32",
            format_args!(r#""samples":{n},"blocks_per_call":1"#),
            || fingerprint(values.iter().copied().flat_map(i32::to_le_bytes)),
        );
        case.entry(
            Implementation::new(
                "encoder-residual-energy-f32",
                KernelSource::generic(encoder_isa()),
            ),
            || (),
            |()| {
                let mut sums = [0.0f32; 8];
                for (i, &v) in values.iter().enumerate() {
                    sums[i % 8] += v as f32 * v as f32;
                }
                sums.iter().sum::<f32>().to_bits()
            },
            |()| crate::kernels::residual_energy_f32(backend, black_box(values)).to_bits(),
        );
    }
}

fn forward(depth: BitDepth, residual: &[i32]) {
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let adst = InverseTransform2dDim::Kernel(InverseTransform1dType::Adst);
    for (name, w, h, row, kind) in [
        ("forward_transform_2d", 4, 4, dct, "dct"),
        ("forward_transform_2d/4x4", 2, 2, dct, "dct"),
        ("forward_transform_2d/8x8", 3, 3, dct, "dct"),
        ("forward_transform_2d/4x4/adst-dct", 2, 2, adst, "adst"),
        ("forward_transform_2d/8x8/adst-dct", 3, 3, adst, "adst"),
        ("forward_transform_2d/8x16/adst-dct", 3, 4, adst, "adst"),
        ("forward_transform_2d/32x32", 5, 5, dct, "dct"),
        ("forward_transform_2d/16x32", 4, 5, dct, "dct"),
        ("forward_transform_2d/32x16", 5, 4, dct, "dct"),
        ("forward_transform_2d/16x64/paired", 4, 6, dct, "dct"),
        ("forward_transform_2d/32x64/paired", 5, 6, dct, "dct"),
        ("forward_transform_2d/64x16/paired", 6, 4, dct, "dct"),
        ("forward_transform_2d/64x32/paired", 6, 5, dct, "dct"),
        ("forward_transform_2d/64x64/paired", 6, 6, dct, "dct"),
    ] {
        let tx = ForwardTransform2d::new(w, h, row, dct, depth).unwrap();
        let pixels = tx.residual_len();
        let residual = &residual[..pixels];
        let (cw, ch) = (tx.coeff_width(), tx.coeff_height());
        let count = cw * ch;
        let [width, height] = [1 << w, 1 << h];
        let (id, scratch) = if tx.pairs_samples() {
            ("encoder-forward-paired", "thread-local-warm")
        } else if cw == 4 {
            ("encoder-forward-four-lane", "stack")
        } else {
            ("encoder-forward-eight-lane", "stack")
        };
        let initial = || vec![i32::MAX; count + 1];
        let case = Workload::new(
            depth,
            name,
            "forward-transform-2d",
            format_args!(
                r#""shape":[{width},{height}],"active_shape":[{cw},{ch}],"row_transform":"{kind}","column_transform":"dct","scratch":"{scratch}","sample_bytes":4,"guard":{},"blocks_per_call":1,"pixels_per_call":{pixels},"seeds":[1,7]"#,
                i32::MAX
            ),
            || {
                fingerprint(
                    residual
                        .iter()
                        .copied()
                        .chain(initial())
                        .flat_map(i32::to_le_bytes),
                )
            },
        );
        let backend = crate::test_simd_backend();
        let ready = || {
            if tx.pairs_samples() {
                kernels()
                    .forward_transform_2d(backend, &tx, residual, &mut vec![0; count])
                    .unwrap();
            }
            initial()
        };
        #[cfg(target_arch = "x86_64")]
        let wide = tx.wide_token(backend).is_some();
        #[cfg(not(target_arch = "x86_64"))]
        let wide = false;
        let implementation =
            if tx.pairs_samples() && (wide || width == 64 && backend.name() == "avx512") {
                Implementation::new(id, KernelSource::Composite)
            } else if wide {
                Implementation::new(
                    "encoder-forward-sixteen-lane",
                    KernelSource::generic("avx512"),
                )
            } else {
                id.into()
            };
        pair!(case, implementation, ready, |kernel, dst| {
            kernel
                .forward_transform_2d(backend, &tx, black_box(residual), &mut dst[..count])
                .unwrap();
        });
    }
}

fn lossless(depth: BitDepth, source: &[u16]) {
    let backend = crate::test_simd_backend();
    let reference = samples(16, depth, 17);
    let input = std::array::from_fn(|i| i32::from(source[i]) - i32::from(reference[i]));
    for dpcm in [
        None,
        Some(DpcmDirection::Horizontal),
        Some(DpcmDirection::Vertical),
    ] {
        let case = Workload::new(
            depth,
            &format!("forward_lossless_4x4/{dpcm:?}"),
            "forward-lossless",
            format_args!(
                r#""shape":[4,4],"dpcm":"{dpcm:?}","sample_bytes":4,"blocks_per_call":1,"pixels_per_call":16,"seeds":[1,17]"#
            ),
            || fingerprint(input.into_iter().flat_map(i32::to_le_bytes)),
        );
        let inverse = InverseTransform2dOuter::resolve(0, 2, 2, false, true, depth, dpcm).unwrap();
        case.checked(
            "",
            "encoder-forward-walsh-hadamard",
            || (),
            |()| forward_lossless_4x4(backend, black_box(&input), dpcm),
            |label, (), output| {
                let mut restored = [0; 16];
                inverse_transform_2d_outer_with(
                    crate::test_simd_backend(),
                    &inverse,
                    &output.map(|value| value * 8),
                    &mut restored,
                    &mut [7; 1024],
                )
                .unwrap();
                assert_eq!(restored, input, "{label}, inverse round trip");
            },
        );
    }
}

fn energy_implementation(
    id: &str,
    backend: splot_core::simd::SimdBackend,
    n: usize,
) -> Implementation<'_> {
    #[cfg(target_arch = "x86_64")]
    if crate::kernels::quantize::wide_energy_token(backend, n).is_some() {
        return Implementation::wide_generic(id);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, n);
    Implementation::from(id)
}

fn limited_energy(depth: BitDepth, residual: &[i32]) {
    let backend = crate::test_simd_backend();
    let limit = 16_384.125f32;
    for n in [8, 16, 24, 32, 56, 64, 72, 80, 128, 256, 512, 1024] {
        let values = &residual[..n];
        let case = Workload::new(
            depth,
            &format!("limited_energy/{n}"),
            "limited-energy",
            format_args!(r#""coefficients":{n},"limit":{limit},"blocks_per_call":1"#),
            || fingerprint(values.iter().copied().flat_map(i32::to_le_bytes)),
        );
        case.entry(
            if n <= crate::kernels::quantize::LIMITED_BASELINE_MAX {
                Implementation::new(
                    "encoder-limited-energy",
                    KernelSource::generic(build_backend()),
                )
            } else {
                energy_implementation("encoder-limited-energy", backend, n)
            },
            || (),
            |()| {
                let mut capped = [0.0f32; 8];
                let mut total = [0.0f32; 8];
                for (i, &coeff) in values.iter().enumerate() {
                    let square = coeff as f32 * coeff as f32;
                    capped[i % 8] += square.min(limit);
                    total[i % 8] += square;
                }
                [capped, total].map(|lanes| lanes.iter().sum::<f32>().to_bits())
            },
            |()| {
                crate::kernels::limited_energy(backend, black_box(values), black_box(limit))
                    .map(f32::to_bits)
            },
        );
    }
}

fn screen_energy(depth: BitDepth, residual: &[i32]) {
    let backend = crate::test_simd_backend();
    let (level, step, unit) = (1385.0f32, 11.114f32, 16_777_216.0f32 / 373_876.0);
    for n in [16, 32, 64, 72, 128, 256, 512, 1024, 2048, 4096] {
        let values = &residual[..n];
        let case = Workload::new(
            depth,
            &format!("screen_energy/{n}"),
            "screen-energy",
            format_args!(
                r#""coefficients":{n},"level":{level},"step_log2":{step},"unit":{unit},"blocks_per_call":1"#
            ),
            || fingerprint(values.iter().copied().flat_map(i32::to_le_bytes)),
        );
        case.entry(
            energy_implementation("encoder-screen-energy", backend, n),
            || (),
            |()| {
                let mut sums = [[0.0f32; 8]; 2];
                for (i, &value) in values.iter().enumerate() {
                    let energy = value as f32 * value as f32 * unit;
                    let log2 = energy.to_bits() as i32 as f32 / 8_388_608.0 - 127.0;
                    sums[0][i % 8] += energy.min(level + 256.0 * (log2 - step).max(0.0));
                    sums[1][i % 8] += energy;
                }
                sums.map(|lanes| lanes.iter().sum::<f32>().to_bits())
            },
            |()| {
                crate::kernels::screen_energy(
                    backend,
                    black_box(values),
                    black_box(unit),
                    black_box([level, step]),
                )
                .map(f32::to_bits)
            },
        );
    }
}

fn palette_loss(depth: BitDepth, source: &[u16]) {
    let backend = crate::test_simd_backend();
    let (level, step, unit) = (1385.0f32, 11.114f32, 16_777_216.0f32 / 373_876.0);
    let values: [(u32, u16); 64] =
        core::array::from_fn(|i| (1 + u32::from(source[i + 64] % 31), source[i]));
    #[cfg(target_arch = "x86_64")]
    let wide = backend.avx512_token().is_some();
    #[cfg(not(target_arch = "x86_64"))]
    let wide = false;
    for (n, k) in [
        (3, 2),
        (7, 4),
        (9, 8),
        (15, 8),
        (16, 8),
        (17, 8),
        (31, 8),
        (32, 8),
        (63, 8),
        (64, 8),
    ] {
        let values = &values[..n];
        let mut palette: [u16; 8] = core::array::from_fn(|i| source[i + 128]);
        let colors = &mut palette[..k];
        colors.sort_unstable();
        let colors = &*colors;
        let case = Workload::new(
            depth,
            &format!("palette_loss/{n}/{k}"),
            "palette-loss",
            format_args!(
                r#""values":{n},"colors":{k},"level":{level},"step_log2":{step},"unit":{unit},"blocks_per_call":1"#
            ),
            || {
                fingerprint(
                    values
                        .iter()
                        .flat_map(|&(count, value)| {
                            count.to_le_bytes().into_iter().chain(value.to_le_bytes())
                        })
                        .chain(colors.iter().flat_map(|v| v.to_le_bytes())),
                )
            },
        );
        let isa = if n > 8 && wide {
            "avx512"
        } else {
            encoder_isa()
        };
        case.entry(
            Implementation::new("encoder-palette-loss", KernelSource::generic(isa)),
            || (),
            |()| {
                values
                    .iter()
                    .map(|&(count, value)| {
                        let distance = f32::from(crate::palette::nearest(colors, value).1);
                        let energy = distance * distance * unit;
                        let log2 = energy.to_bits() as i32 as f32 / 8_388_608.0 - 127.0;
                        count as f32 * energy.min(level + 256.0 * (log2 - step).max(0.0))
                    })
                    .sum::<f32>()
                    .to_bits()
            },
            |()| {
                crate::kernels::palette_loss(
                    backend,
                    black_box(values),
                    black_box(colors),
                    black_box(unit),
                    black_box([level, step]),
                )
                .to_bits()
            },
        );
    }
}

fn quantize(depth: BitDepth, coefficients: &[i32]) {
    let backend = crate::test_simd_backend();
    let weights = std::array::from_fn::<_, 256, _>(|i| 24 + (i % 24) as u8);
    let zeros = [0; 256];
    let rounding_q8 = 96;
    for (suffix, values, w) in [
        ("", coefficients, &[][..]),
        ("/zero", &zeros[..], &[][..]),
        ("_weighted", coefficients, &weights[..]),
        ("/7", &coefficients[..7], &[][..]),
        ("/8", &coefficients[..8], &[][..]),
        ("/9", &coefficients[..9], &[][..]),
        ("/16", &coefficients[..16], &[][..]),
        ("/64", &coefficients[..64], &[][..]),
        ("_weighted/9/short", &coefficients[..9], &weights[..7]),
    ] {
        let len = values.len();
        let quantizer = Quantizer::new(160, 240, 2, depth, rounding_q8)
            .unwrap()
            .with_weights((!w.is_empty()).then_some(w))
            .unwrap();
        macro_rules! quantizer_case {
            ($method:ident, $id:literal $(, $dq:ident)?) => {{
                let initial = || std::array::from_fn(|_| vec![i32::MAX; len + 1]);
                let digest = || {
                    fingerprint(
                        values
                            .iter()
                            .copied()
                            .chain(initial().into_iter().flatten())
                            .flat_map(i32::to_le_bytes)
                            .chain(w.iter().copied()),
                    )
                };
                let op = stringify!($method);
                let case = Workload::new(depth, &format!("{op}{suffix}"), op,
                    format_args!(r#""coefficients":{len},"sample_bytes":4,"guards":{},"weights":{},"q_dc":160,"q_ac":240,"denom":2,"rounding_q8":{rounding_q8},"seeds":[1,7]"#, i32::MAX, w.len()), digest);
                let implementation = Implementation::from($id);
                #[cfg(target_arch = "x86_64")]
                let implementation = if quantizer.wide_token(backend, len).is_some() {
                    Implementation::new($id, KernelSource::GenericSimd("avx512"))
                } else {
                    implementation
                };
                pair!(case, implementation, initial, |kernel, [levels $(, $dq)?]| kernel.$method(
                    backend, &quantizer, black_box(values), &mut levels[..len] $(, &mut $dq[..len])?
                ).unwrap());
            }};
        }
        quantizer_case!(quantize_levels, "encoder-quantize-levels");
        quantizer_case!(quantize, "encoder-quantize", dequant);
        quantizer_case!(quantize_error, "encoder-quantize-error", dequant);
    }
}

fn ist(depth: BitDepth, coefficients: &[i32]) {
    use crate::encoder_syntax::{TxType, type_scan};
    use crate::kernels::{ist, rdoq::RdoqBlock};
    for (suffix, side, n, kernel, kind, transpose, scan) in [
        ("", 8, 20, 1, 2, false, TransformClass::TwoD),
        ("/4x4", 4, 8, 0, 1, false, TransformClass::TwoD),
        ("/16x16", 16, 32, 0, 1, false, TransformClass::TwoD),
        ("/8x8/set0-type1", 8, 32, 0, 1, false, TransformClass::TwoD),
        ("/8x8/set0-type2", 8, 32, 0, 2, false, TransformClass::TwoD),
        ("/8x8/transposed", 8, 20, 1, 2, true, TransformClass::TwoD),
        (
            "/8x8/horizontal",
            8,
            20,
            1,
            2,
            false,
            TransformClass::Horizontal,
        ),
        (
            "/8x8/vertical",
            8,
            20,
            1,
            2,
            false,
            TransformClass::Vertical,
        ),
    ] {
        let name = format!("forward_ist{suffix}");
        let layout = secondary_transform_layout(&SecondaryInverseTransform {
            w: side,
            h: side,
            n,
            kernel,
            sec_tx_type: kind,
            primary_scan_class: scan,
            transpose,
            bit_depth: depth,
        })
        .unwrap();
        let len = if suffix.is_empty() { 256 } else { side * side };
        let values = &coefficients[..len];
        let initial = || vec![i32::MAX; len + 1];
        let digest = || {
            fingerprint(
                values
                    .iter()
                    .copied()
                    .chain(initial())
                    .flat_map(i32::to_le_bytes),
            )
        };
        let geometry = format!(
            r#""shape":[{side},{side}],"count":{n},"kernel":{kernel},"secondary_type":{kind},"transpose":{transpose},"scan":"{scan:?}","blocks_per_call":1"#
        );
        let fields = format!(
            r#""coefficients":{len},"sample_bytes":4,"guard":{},"seeds":[1,7]"#,
            i32::MAX
        );
        let case = Workload::new(
            depth,
            &name,
            "forward-ist",
            format_args!("{fields},{geometry}"),
            digest,
        );
        let backend = crate::test_simd_backend();
        pair!(case, "encoder-forward-ist", initial, |kernel, dst| {
            kernel
                .forward_ist(
                    backend,
                    black_box(&layout),
                    black_box(values),
                    &mut dst[..len],
                )
                .unwrap();
        });

        let values = &values[..side * side];
        let corner = ist::Corner::new(backend, &layout, values).unwrap();
        let weighted = side == 16 || scan == TransformClass::Vertical;
        let weights = std::array::from_fn::<_, 256, _>(|i| 32 + (i % 64) as u8);
        let block = RdoqBlock {
            dc_q2: 288,
            ac_q2: 416,
            dq_denom: 1,
            bit_depth: depth,
            log2_width: side.ilog2(),
            log2_height: side.ilog2(),
            plane: 0,
            tx_type: TxType::DctDct,
            qm: weighted.then_some(&weights[..values.len()]),
            freq_weight_alpha: 0,
        };
        for (tcq_on, mode) in [(false, ""), (true, "/tcq")] {
            let params = ist::IstScoreParams {
                coeff_unit_q24: 3_456_789,
                dq_no_tcq: 1,
                tcq_on,
                base_sign_lf_q8: 512,
                base_sign_hf_q8: 640,
            };
            let fields = format!(
                r#""coefficients":{},"sample_bytes":4,"seeds":[1,7],"qm":{weighted},"tcq":{tcq_on},"q2":[288,416],"unit_q24":3456789,"sign_q8":[512,640],{geometry}"#,
                values.len()
            );
            let digest = || {
                fingerprint(
                    values
                        .iter()
                        .copied()
                        .flat_map(i32::to_le_bytes)
                        .chain(block.qm.unwrap_or_default().iter().copied()),
                )
            };
            let rank = Workload::new(
                depth,
                &format!("ist_rd_score{suffix}{mode}"),
                "ist-rd-score",
                format_args!("{fields}"),
                digest,
            );
            rank.entry(
                "encoder-ist-rd-score",
                || (),
                |()| {
                    let mut output = [0; 256];
                    ist::forward_scalar(backend, &layout, values, &mut output[..values.len()])
                        .unwrap();
                    score_reference(&output, layout.inputs, &block, &params)
                },
                |()| {
                    ist::rd_score(
                        backend,
                        black_box(&layout),
                        black_box(&corner),
                        black_box(&block),
                        black_box(&params),
                    )
                },
            );
            if matches!(suffix, "" | "/4x4" | "/16x16") {
                let positions = type_scan(side, side, block.tx_type).unwrap();
                let plain = Workload::new(
                    depth,
                    &format!("ist_plain_score{suffix}{mode}"),
                    "ist-plain-score",
                    format_args!("{fields}"),
                    digest,
                );
                plain.variant(
                    "scalar",
                    Implementation::new("encoder-ist-plain-score", KernelSource::Scalar)
                        .production(),
                    || (),
                    |()| {
                        ist::plain_rd_score(
                            black_box(&block),
                            black_box(values),
                            black_box(positions),
                            black_box(&params),
                        )
                    },
                    |()| score_reference(values, &positions[..n], &block, &params),
                );
            }
        }
    }
}

fn score_reference(
    values: &[i32],
    positions: &[u16],
    block: &crate::kernels::rdoq::RdoqBlock<'_>,
    params: &crate::kernels::ist::IstScoreParams,
) -> i64 {
    let unit = u128::from(params.coeff_unit_q24);
    let denom = u128::from(params.dq_no_tcq) * if params.tcq_on { 16 } else { 8 };
    let mut total = 0;
    for (i, &pos) in positions.iter().enumerate() {
        let index = usize::from(pos);
        let step = ((u128::from(block.q2(index)) + denom / 2) / denom).max(1);
        let magnitude = u128::from(values[index].unsigned_abs());
        let level = (magnitude + step / 2) / step;
        if level != 0 {
            let sign = if i < 4 {
                params.base_sign_lf_q8
            } else {
                params.base_sign_hf_q8
            };
            let cost = unit * step * step / (12 << 24) + u128::from(sign + 512 * level.ilog2());
            total += ((unit * magnitude * magnitude) >> 24).saturating_sub(cost);
        }
    }
    i64::try_from(total).unwrap()
}

fn trellis(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let backend = crate::simd_backend();
    let branches = tcq::Branches {
        levels: std::array::from_fn(|i| (i64::from(source[i]) - i64::from(source[8 + i])) << 16),
        rate: std::array::from_fn(|i| std::array::from_fn(|j| u32::from(prediction[8 * i + j]))),
    };
    let equal = tcq::Branches {
        levels: [0; 4],
        rate: std::array::from_fn(|_| [3; TCQ_STATES]),
    };
    for (name, prev, branch) in [
        ("tcq_step", [80; TCQ_STATES], &branches),
        ("tcq_step/ties", [80; TCQ_STATES], &equal),
        (
            "tcq_step/mixed",
            std::array::from_fn(|i| if i % 2 == 0 { 80 } else { tcq::UNREACHED }),
            &branches,
        ),
    ] {
        let digest = || {
            fingerprint(
                prev.iter()
                    .chain(&branch.levels)
                    .flat_map(|x| x.to_le_bytes())
                    .chain(
                        branch
                            .rate
                            .as_flattened()
                            .iter()
                            .flat_map(|x| x.to_le_bytes()),
                    ),
            )
        };
        let case = Workload::new(
            depth,
            name,
            "tcq-step",
            format_args!(r#""states":8,"lambda":300"#),
            digest,
        );
        case.entry(
            "encoder-tcq-step",
            || (),
            |()| tcq::step_scalar(black_box(&prev), black_box(branch), 300),
            |()| tcq::step_simd(backend, black_box(&prev), black_box(branch), 300),
        );
    }
}
