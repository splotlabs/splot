// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    DpcmDirection, InverseTransform1dType, InverseTransform2dDim, InverseTransform2dOuter,
    SecondaryInverseTransform, TransformClass, inverse_transform_2d_outer_with,
    secondary_transform_layout,
};

use super::case::{Case, Inputs};
use super::*;

pub(super) fn measure_all(depth: BitDepth) {
    let source = samples(64 * 64, depth, 1);
    let prediction = samples(64 * 64, depth, 7);
    let coefficients: Vec<_> = source
        .iter()
        .zip(&prediction)
        .map(|(&a, &b)| i32::from(a) - i32::from(b))
        .collect();
    forward(depth, &coefficients);
    secondary(depth, &coefficients[..256]);
    quantize(depth, &coefficients[..256]);
    cctx(depth, &coefficients[..256]);
    trellis(depth, &source, &prediction);

    let reference = samples(16, depth, 17);
    let residual = std::array::from_fn(|i| i32::from(source[i]) - i32::from(reference[i]));
    lossless(depth, &residual);
}

fn forward(depth: BitDepth, coefficients: &[i32]) {
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let adst = InverseTransform2dDim::Kernel(InverseTransform1dType::Adst);
    for (name, lw, lh, kind, row) in [
        ("forward_transform_2d", 4, 4, "dct-dct", dct),
        ("forward_transform_2d/4x4", 2, 2, "dct-dct", dct),
        ("forward_transform_2d/8x16/adst-dct", 3, 4, "adst-dct", adst),
        ("forward_transform_2d/32x32", 5, 5, "dct-dct", dct),
        ("forward_transform_2d/64x64/paired", 6, 6, "dct-dct", dct),
    ] {
        let tx = ForwardTransform2d::new(lw, lh, row, dct, depth).unwrap();
        let residual = &coefficients[..tx.residual_len()];
        let (w, h) = (1 << lw, 1 << lh);
        let (cw, ch) = (tx.coeff_width(), tx.coeff_height());
        let count = cw * ch;
        let paired = w != cw || h != ch;
        let scratch = if paired { "thread-local-warm" } else { "stack" };
        let out = || vec![i32::MAX; count + 1];
        Case::new(
            depth, name, "forward-transform-2d",
            format_args!(r#""shape":[{w},{h}],"coefficient_shape":[{cw},{ch}],"transform":"{kind}","scratch":"{scratch}","sample_bytes":4,"offsets":[0,0],"units":"samples","seeds":[1,7],"guard":{},"mutable_state":"overwrite","blocks_per_call":1,"pixels_per_call":{}"#, i32::MAX, w * h),
            || Inputs::default().add(residual).add(&out()),
        )
        .pair(
            if paired { "encoder-forward-paired" } else if w == 4 { "encoder-forward-four-lane" } else { "encoder-forward-eight-lane" },
            out,
            |out| ScalarKernels.forward_transform_2d(&tx, black_box(residual), &mut out[..count]),
            |out| kernels().forward_transform_2d(&tx, black_box(residual), &mut out[..count]),
        );
    }
}

fn lossless(depth: BitDepth, residual: &[i32; 16]) {
    let backend = crate::test_simd_backend();
    for dpcm in [
        None,
        Some(DpcmDirection::Horizontal),
        Some(DpcmDirection::Vertical),
    ] {
        let selector = format!("forward_lossless_4x4/{dpcm:?}");
        let params = InverseTransform2dOuter::resolve(0, 2, 2, false, true, depth, dpcm).unwrap();
        Case::new(
            depth, &selector, "forward-lossless",
            format_args!(r#""shape":[4,4],"transform":"walsh-hadamard","dpcm":"{dpcm:?}","sample_bytes":4,"seeds":[1,17],"blocks_per_call":1,"pixels_per_call":16"#),
            || Inputs::default().add(residual),
        )
        .checked("", "encoder-forward-walsh-hadamard", || (),
            |()| forward_lossless_4x4(black_box(residual), dpcm),
            |label, (), output| {
                let dequant = output.map(|level| level * 8);
                let mut restored = [0; 16];
                inverse_transform_2d_outer_with(backend, &params, &dequant, &mut restored).unwrap();
                assert_eq!(&restored, residual, "{label}, inverse round trip");
            },
        );
    }
}

fn secondary(depth: BitDepth, coefficients: &[i32]) {
    use TransformClass::{Horizontal, TwoD, Vertical};

    let clipped: Vec<_> = coefficients[..64]
        .iter()
        .map(|&value| value * 4096)
        .collect();
    for (name, w, h, n, kernel, tx_type, transpose, pattern, scan) in [
        ("forward_ist", 8, 8, 20, 1, 2, false, "seeded", TwoD),
        ("forward_ist/4x4", 4, 4, 8, 0, 1, false, "seeded", TwoD),
        (
            "forward_ist/8x8/transposed",
            8,
            8,
            20,
            1,
            2,
            true,
            "seeded",
            TwoD,
        ),
        (
            "forward_ist/8x8/clipped",
            8,
            8,
            20,
            1,
            2,
            false,
            "clipped",
            TwoD,
        ),
        (
            "forward_ist/8x8/horizontal",
            8,
            8,
            20,
            1,
            2,
            false,
            "seeded",
            Horizontal,
        ),
        (
            "forward_ist/8x8/vertical",
            8,
            8,
            20,
            1,
            2,
            false,
            "seeded",
            Vertical,
        ),
    ] {
        let layout = secondary_transform_layout(&SecondaryInverseTransform {
            w,
            h,
            n,
            kernel,
            sec_tx_type: tx_type,
            primary_scan_class: scan,
            transpose,
            bit_depth: depth,
        })
        .unwrap();
        let count = if name == "forward_ist" { 256 } else { w * h };
        let initial = || vec![i32::MAX; count + 1];
        let reference = if pattern == "clipped" {
            &clipped[..count]
        } else {
            &coefficients[..count]
        };
        let reset = |out: &mut Vec<i32>| out[..count].copy_from_slice(black_box(reference));
        let restore_control = format!("{name}/restore");
        let inputs = || Inputs::default().add(reference).add(&initial());
        Case::new(
            depth, name, "forward-ist",
            format_args!(r#""shape":[{w},{h}],"coefficient_storage":{count},"count":{n},"kernel":{kernel},"secondary_type":{tx_type},"transpose":{transpose},"scan_class":"{scan:?}","pattern":"{pattern}","seeds":[1,7],"guard":{},"mutable_state":"restore-coefficients","blocks_per_call":1,"copy_control":"encode/{}/{restore_control}""#, i32::MAX, depth.bits()),
            inputs,
        )
        .pair("encoder-forward-ist", initial,
            |out| { reset(out); ScalarKernels.forward_ist(black_box(&layout), &mut out[..count]) },
            |out| { reset(out); kernels().forward_ist(black_box(&layout), &mut out[..count]) },
        );
        Case::new(
            depth, &restore_control, "restore-coefficients",
            format_args!(r#""coefficient_storage":{count},"seeds":[1,7],"guard":{},"mutable_state":"copy-only","blocks_per_call":1"#, i32::MAX),
            inputs,
        )
        .variant("", "copy-only", initial,
            |out| { for (target, &value) in out.iter_mut().zip(reference) { *target = value; } },
            reset,
        );
    }
}

fn quantize(depth: BitDepth, coefficients: &[i32]) {
    let weights = std::array::from_fn::<_, 256, _>(|i| 24 + (i % 24) as u8);
    let zeros = [0; 256];
    let sparse = [0, 40, 0, 0, -180, 0, 0, 37, 0, 0, 0, 0, 0, 0, 0, -220, 0];
    for (suffix, coeffs, weights, pattern) in [
        ("", coefficients, &[][..], "seeded"),
        ("/zero", &zeros[..], &[][..], "all-zero"),
        ("_weighted", coefficients, &weights[..], "seeded"),
        ("/tail/7", &sparse[..7], &[][..], "sparse"),
        ("/tail/8", &sparse[..8], &[][..], "sparse"),
        ("/tail/9", &sparse[..9], &[][..], "sparse"),
        (
            "_weighted/short-table",
            &sparse[..],
            &weights[..15],
            "sparse",
        ),
    ] {
        let q = Quantizer::new(160, 240, 2, depth, 96).unwrap();
        let q = if weights.is_empty() {
            q
        } else {
            q.with_weights(Some(weights)).unwrap()
        };
        let count = coeffs.len();
        let guard = i32::MAX;
        let initial = || [vec![guard; count + 1], vec![guard; count + 1]];
        macro_rules! run {
            ($name:ident) => {
                Case::new(
                    depth, &format!("{}{suffix}", stringify!($name)), stringify!($name),
                    format_args!(r#""coefficient_count":{count},"dc_quant":160,"ac_quant":240,"dq_denom":2,"rounding_q8":96,"weight_count":{},"sample_bytes":4,"offsets":[0,0,0],"units":"coefficients","pattern":"{pattern}","seeds":[1,7],"guard":{guard},"mutable_state":"overwrite""#, weights.len()),
                    || Inputs::default().add(coeffs).add(weights).add(&initial()[0]).add(&initial()[1]),
                )
                .pair(concat!("encoder-", stringify!($name)), initial,
                    |[levels, dequant]| ScalarKernels.$name(&q, black_box(coeffs), &mut levels[..count], &mut dequant[..count]),
                    |[levels, dequant]| kernels().$name(&q, black_box(coeffs), &mut levels[..count], &mut dequant[..count]),
                );
            };
        }
        run!(quantize);
        run!(quantize_error);
    }
}

fn trellis(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let branches = tcq::Branches {
        dist: std::array::from_fn(|i| std::array::from_fn(|j| u64::from(source[8 * i + j]))),
        rate: std::array::from_fn(|i| std::array::from_fn(|j| u32::from(prediction[8 * i + j]))),
    };
    for (name, prev, branches, pattern) in [
        ("tcq_step", [80; tcq::STATES], branches, "seeded"),
        (
            "tcq_step/tied",
            [80; tcq::STATES],
            tcq::Branches::default(),
            "ties",
        ),
        (
            "tcq_step/limits",
            [
                80,
                tcq::UNREACHED,
                tcq::MAX_COST,
                tcq::UNREACHED,
                23,
                tcq::MAX_COST,
                80,
                90,
            ],
            branches,
            "saturated-and-unreached",
        ),
    ] {
        let lambda = 300;
        Case::new(
            depth, name, "tcq-step",
            format_args!(r#""state_count":{},"slots_per_state":3,"lambda":{lambda},"pattern":"{pattern}","seeds":[1,7]"#, tcq::STATES),
            || Inputs::default().add(&prev).add(branches.dist.as_flattened()).add(branches.rate.as_flattened()),
        )
        .pair("encoder-tcq-step", || (),
            |()| ScalarKernels.tcq_step(black_box(&prev), black_box(&branches), lambda),
            |()| kernels().tcq_step(black_box(&prev), black_box(&branches), lambda),
        );
    }
}

fn cctx(depth: BitDepth, coefficients: &[i32]) {
    let reverse: Vec<_> = coefficients.iter().copied().rev().collect();
    for count in [256, 64, 60, 7, 8, 9] {
        let stem = if count == 256 {
            String::from("cctx_stats")
        } else {
            format!("cctx_stats/{count}")
        };
        cctx_stats(
            depth,
            &stem,
            &coefficients[..count],
            &reverse[..count],
            "seeded-residual-and-reverse",
        );
    }
    let frame = crate::cfl_filter::sited_frame(crate::PixelFormat::Yuv420, 1, depth);
    let [luma, u, _] = frame.planes();
    let [luma_size, chroma_size, _] = frame.plane_sizes() else {
        unreachable!("The fixture uses three planes");
    };
    let row = |y: usize| &luma[y * luma_size.width()..][..luma_size.width()];
    let weights = crate::encoder_syntax::CFL_FILTERS_420[1];
    let (mut downsampled, mut chroma) = ([0; 64], [0; 64]);
    for (y, (dst, c)) in downsampled
        .chunks_exact_mut(8)
        .zip(chroma.chunks_exact_mut(8))
        .enumerate()
    {
        let at = 2 * y;
        let rows = [row(at.saturating_sub(1)), row(at), row(at + 1)];
        ScalarKernels.cfl_downsample(&weights, rows, dst);
        for (sample, &value) in c.iter_mut().zip(&u[y * chroma_size.width()..][..8]) {
            *sample = i32::from(value);
        }
    }
    cctx_stats(
        depth,
        "cctx_stats/64/cfl-fit",
        &downsampled,
        &chroma,
        "sited-420-filter-1-u-block",
    );
    let extremes = [
        i32::from(depth.max_sample()) * 256,
        -i32::from(depth.max_sample()) * 256,
    ];
    let u: [i32; 9] = std::array::from_fn(|i| extremes[i % 2]);
    let v: [i32; 9] = std::array::from_fn(|i| extremes[usize::from(i.is_multiple_of(3))]);
    cctx_stats(
        depth,
        "cctx_stats/9/extremes",
        &u,
        &v,
        "signed-coefficient-extremes",
    );
    for (name, count) in [
        ("cctx_rotate", 256),
        ("cctx_rotate/60", 60),
        ("cctx_rotate/7", 7),
        ("cctx_rotate/8", 8),
        ("cctx_rotate/9", 9),
    ] {
        let (u, v) = (&coefficients[..count], &reverse[..count]);
        let guard = i32::MAX;
        let initial = || [vec![guard; count + 1], vec![guard; count + 1]];
        let reset = |[dst_u, dst_v]: &mut [Vec<i32>; 2]| {
            dst_u[..count].copy_from_slice(black_box(u));
            dst_v[..count].copy_from_slice(black_box(v));
        };
        let inputs = || {
            Inputs::default()
                .add(u)
                .add(v)
                .add(&initial()[0])
                .add(&initial()[1])
        };
        Case::new(
            depth, name, "cctx-rotate",
            format_args!(r#""coefficient_count":{count},"sample_bytes":4,"offsets":[0,0],"units":"coefficients","rotation":[181,181],"pattern":"seeded-residual-and-reverse","seeds":[1,7],"guard":{guard},"mutable_state":"restore-coefficients","copy_control":"encode/{}/{name}/restore""#, depth.bits()),
            inputs,
        )
        .pair("encoder-cctx-rotate", initial,
            |out| {
                reset(out);
                let [u, v] = out;
                ScalarKernels.cctx_rotate(&mut u[..count], &mut v[..count], [181, 181]);
            },
            |out| {
                reset(out);
                let [u, v] = out;
                kernels().cctx_rotate(&mut u[..count], &mut v[..count], [181, 181]);
            },
        );
        Case::new(
            depth, &format!("{name}/restore"), "restore-cctx-coefficients",
            format_args!(r#""coefficient_count":{count},"sample_bytes":4,"seeds":[1,7],"guard":{guard},"mutable_state":"copy-only""#),
            inputs,
        )
        .variant("", "copy-only", initial,
            |[dst_u, dst_v]| {
                for (target, &value) in dst_u.iter_mut().zip(u) { *target = value; }
                for (target, &value) in dst_v.iter_mut().zip(v) { *target = value; }
            },
            reset,
        );
    }
}

fn cctx_stats(depth: BitDepth, stem: &str, u: &[i32], v: &[i32], pattern: &str) {
    let count = u.len();
    let case = Case::new(
        depth,
        stem,
        "cctx-stats",
        format_args!(
            r#""coefficient_count":{count},"sample_bytes":4,"offsets":[0,0],"units":"coefficients","pattern":"{pattern}""#
        ),
        || Inputs::default().add(u).add(v),
    );
    let oracle = |(): &mut ()| ScalarKernels.cctx_stats(black_box(u), black_box(v));
    case.pair(
        cctx::stats_implementation(count),
        || (),
        oracle,
        |()| kernels().cctx_stats(black_box(u), black_box(v)),
    );
    case.variant(
        "/generic",
        "encoder-cctx-stats-generic",
        || (),
        oracle,
        |()| cctx::stats_baseline_generic(black_box(u), black_box(v)),
    );
}
