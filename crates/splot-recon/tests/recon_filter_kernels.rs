// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated reconstruction throughput fixtures. Run in release mode with one test thread.
#![cfg(test)]

#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;

#[path = "recon_filter_kernels/compound.rs"]
mod compound;

#[path = "recon_filter_kernels/direction.rs"]
mod direction;

#[path = "recon_filter_kernels/intra.rs"]
mod intra_fixture;

#[path = "recon_filter_kernels/mhccp.rs"]
mod mhccp;

#[path = "recon_filter_kernels/workspace.rs"]
mod workspace;

#[path = "recon_filter_kernels/atlas_shrink.rs"]
mod atlas_shrink;

#[path = "recon_filter_kernels/surface_fixture.rs"]
mod surface_fixture;
use surface_fixture::{nearest, qualify, sample_bytes};

use std::hint::black_box;

use kernel_timing::{KernelSource, measure};
use splot_core::simd::ResolvedBackend;

#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
use splot_recon::*;

fn samples<T: ReconSample>(len: usize, depth: BitDepth) -> Vec<T> {
    let mut state = 0x9835_67abu32;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            T::try_from_u16((state >> 16) as u16 & depth.max_sample()).unwrap()
        })
        .collect()
}

fn prime_output<T: ReconSample>(out: &mut [T], expected: &[u16]) {
    assert_eq!(out.len(), expected.len());
    for (sample, &value) in out.iter_mut().zip(expected) {
        *sample = T::try_from_u16(value ^ 1).unwrap();
    }
}

fn check_output<T: ReconSample>(out: &[T], expected: &[u16]) {
    assert_eq!(out.len(), expected.len());
    for (&sample, &value) in out.iter().zip(expected) {
        assert_eq!(sample.to_u16(), value);
    }
}

fn restore_samples<T: Copy>(out: &mut [T], original: &[T]) {
    black_box(out).copy_from_slice(black_box(original));
}

/// The in-place IBP, average and edge filter cases include a copy of the original
/// samples. The `restore_samples` selector measures that copy at the same length.
fn intra<T: ReconSample + SummedSample + AtlasSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    log: u8,
) {
    let backend = host.backend();
    let size = IntraRectBlockSize::new(log, log).unwrap();
    let w = size.width();
    let n = w * w;
    let input = samples::<T>(n + 16, depth);
    let left = &input[..w];
    let label = |name| format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
    intra_fixture::blocks(host, depth, size, &input);
    direction::blocks(host, depth, size, &input);
    for (name, decimate) in [("sum", false), ("sum_every_second", true)] {
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{w},"every_second":{decimate}}}"#,
            depth.bits()
        );
        qualify(
            host,
            &label(name),
            &descriptor,
            sample_bytes(left),
            (
                "sample.sum",
                KernelSource::generic(backend.kind().as_str()),
                true,
            ),
            &mut 0,
            |sum| *sum = black_box(sum_samples_with(backend, black_box(left), decimate)),
            |sum| {
                assert_eq!(
                    *sum,
                    left.iter()
                        .step_by(1 + usize::from(decimate))
                        .map(|&v| u32::from(v.to_u16()))
                        .sum()
                );
            },
        );
    }
    let residual: Vec<_> = input[..n]
        .iter()
        .map(|v| i32::from(v.to_u16()) - 128)
        .collect();
    residual_case(host, depth, &label("add_residual"), &input[..n], &residual);
    nearest(
        host,
        depth,
        &label("atlas_resize"),
        &input[..n / 2],
        0,
        n as u32,
        0,
        1,
        n,
    );
    compound::run(host, depth, (w, w, w), &input, false);
    mhccp::run(host, depth, w, &input);
}

fn residual_case<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    label: &str,
    prediction: &[T],
    residual: &[i32],
) {
    let count = prediction.len();
    let max = depth.max_sample();
    let guard = T::try_from_u16(max).unwrap();
    let mut out = vec![guard; count + 2];
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{count},"output_offset_samples":1,"output_guard":{max}}}"#,
        depth.bits()
    );
    let implementation = if T::u8_slice(prediction).is_some() {
        ("residual.add.bytes", KernelSource::Composite, true)
    } else {
        (
            "residual.add.words",
            KernelSource::generic(host.backend().kind().as_str()),
            true,
        )
    };
    qualify(
        host,
        label,
        &descriptor,
        sample_bytes(prediction).chain(residual.iter().flat_map(|v| v.to_le_bytes())),
        implementation,
        &mut out,
        |out| {
            reconstruct_add_residual_with(
                host.backend(),
                black_box(prediction),
                black_box(residual),
                depth,
                &mut out[1..=count],
            )
            .unwrap();
        },
        |out| {
            assert_eq!(out[0].to_u16(), max);
            assert_eq!(out[count + 1].to_u16(), max);
            for (i, (&prediction, &delta)) in prediction.iter().zip(residual).enumerate() {
                let expected =
                    (i64::from(prediction.to_u16()) + i64::from(delta)).clamp(0, i64::from(max));
                assert_eq!(i64::from(out[i + 1].to_u16()), expected);
            }
        },
    );
}

/// Atlas alpha includes restoring the original canvas each call. The `restore_samples`
/// case measures the matching copy for every row, edge and predictor length.
fn atlas<T: AtlasSample>(host: ResolvedBackend, depth: BitDepth) {
    for width in [7, 8, 15, 16, 17, 64, 255, 256, 1920] {
        let texture = samples::<T>(width, depth);
        let canvas: Vec<_> = texture.iter().rev().copied().collect();
        let guard = T::try_from_u16(depth.max_sample()).unwrap();
        let mut out = vec![guard; width + 2];
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"samples":{width},"output_offset_samples":1,"output_guard":{},"reset":"copy"}}"#,
            depth.bits(),
            guard.to_u16()
        );
        qualify(
            host,
            &format!("recon/restore_samples/{}bit/{width}", depth.bits()),
            &descriptor,
            sample_bytes(&canvas),
            ("copy-only", KernelSource::Control, false),
            &mut out,
            |out| restore_samples(&mut out[1..=width], &canvas),
            |out| {
                assert!(
                    out[1..=width]
                        .iter()
                        .zip(&canvas)
                        .all(|(value, wanted)| value.to_u16() == wanted.to_u16())
                );
                assert_eq!(out[0].to_u16(), guard.to_u16());
                assert_eq!(out[width + 1].to_u16(), guard.to_u16());
            },
        );
        let alpha8 = samples::<u8>(width, BitDepth::Eight);
        let alpha10 = samples::<u16>(width, BitDepth::Ten);
        for (bits, alpha) in [
            (8, AtlasAlphaRow::Eight(&alpha8)),
            (10, AtlasAlphaRow::Ten(&alpha10)),
        ] {
            let alpha_word = |i| {
                if bits == 8 {
                    u16::from(alpha8[i])
                } else {
                    alpha10[i]
                }
            };
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"alpha_depth":{bits},"samples":{width},"output_offset_samples":1,"output_guard":{},"reset":"copy"}}"#,
                depth.bits(),
                guard.to_u16()
            );
            qualify(
                host,
                &format!("recon/atlas_alpha/{}bit/alpha{bits}/{width}", depth.bits()),
                &descriptor,
                sample_bytes(&canvas)
                    .chain(sample_bytes(&texture))
                    .chain((0..width).flat_map(|i| alpha_word(i).to_le_bytes())),
                (
                    if bits == 8 {
                        "atlas.blend.alpha-byte"
                    } else {
                        "atlas.blend.alpha-word"
                    },
                    KernelSource::Composite,
                    true,
                ),
                &mut out,
                |out| {
                    let output = &mut out[1..=width];
                    restore_samples(output, &canvas);
                    T::blend_atlas_row(
                        host.backend(),
                        output,
                        black_box(&texture),
                        black_box(alpha),
                    )
                    .unwrap();
                },
                |out| {
                    let denominator = 1u32 << bits;
                    for i in 0..width {
                        let a = u32::from(alpha_word(i));
                        let bg = u32::from(canvas[i].to_u16());
                        let fg = u32::from(texture[i].to_u16());
                        let expected =
                            ((denominator - a) * bg + a * fg + denominator / 2) / denominator;
                        assert_eq!(u32::from(out[i + 1].to_u16()), expected);
                    }
                    assert_eq!(out[0].to_u16(), guard.to_u16());
                    assert_eq!(out[width + 1].to_u16(), guard.to_u16());
                },
            );
        }
    }
    for (width, offset, first, count) in [
        (65, 0, 0, 32),
        (65, 0, 3, 31),
        (6, 1, 1, 3),
        (16, 1, 1, 8),
        (1920, 0, 0, 960),
    ] {
        let input = samples::<T>(offset + width, depth);
        let label = format!(
            "recon/atlas_deinterleave/{}bit/first{first}/{count}",
            depth.bits()
        );
        nearest(
            host,
            depth,
            &label,
            &input,
            offset,
            width as u32,
            first,
            2,
            count,
        );
    }
    let input = samples::<T>(1920, depth);
    let label = format!("recon/atlas_copy/{}bit/first1/1919", depth.bits());
    nearest(host, depth, &label, &input, 0, 1920, 1, 1, 1919);
}

fn atlas_enlargement<T: AtlasSample>(host: ResolvedBackend, depth: BitDepth) {
    let source = samples::<T>(960, depth);
    for (width, first, count) in [
        (1920u32, 0u32, 7usize),
        (1920, 0, 8),
        (1920, 0, 9),
        (1920, 1, 7),
        (1920, 1, 8),
        (1920, 1, 9),
        (1920, 0, 1920),
        (1920, 1, 1919),
        (1921, 1, 1919),
    ] {
        let label = format!(
            "recon/atlas_enlarge/{}bit/960to{width}/first{first}/{count}",
            depth.bits()
        );
        nearest(host, depth, &label, &source, 0, width, first, 1, count);
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn reconstruction_filters() {
    let host = common::selected_backend();
    compound::extra::<u8>(host, BitDepth::Eight);
    compound::extra::<u16>(host, BitDepth::Ten);
    direction::extra::<u8>(host, BitDepth::Eight);
    direction::extra::<u16>(host, BitDepth::Ten);
    intra_fixture::extra::<u8>(host, BitDepth::Eight);
    intra_fixture::extra::<u16>(host, BitDepth::Ten);
    for count in [4, 8, 17] {
        let residual: Vec<i32> = (0..count).map(|i| [-3000, 0, 3000][i % 3]).collect();
        residual_case(
            host,
            BitDepth::Eight,
            &format!("recon/add_residual/8bit/tail{count}"),
            &samples::<u8>(count, BitDepth::Eight),
            &residual,
        );
        residual_case(
            host,
            BitDepth::Ten,
            &format!("recon/add_residual/10bit/tail{count}"),
            &samples::<u16>(count, BitDepth::Ten),
            &residual,
        );
    }
    atlas::<u8>(host, BitDepth::Eight);
    atlas::<u16>(host, BitDepth::Ten);
    atlas_enlargement::<u8>(host, BitDepth::Eight);
    atlas_enlargement::<u16>(host, BitDepth::Ten);
    atlas_shrink::run::<u8>(host, BitDepth::Eight);
    atlas_shrink::run::<u16>(host, BitDepth::Ten);
    for log in [3, 4] {
        intra::<u8>(host, BitDepth::Eight, log);
        intra::<u16>(host, BitDepth::Ten, log);
    }
    workspace::run::<u8>(host, BitDepth::Eight);
    workspace::run::<u16>(host, BitDepth::Ten);
    workspace::clipped::<u8>(host, BitDepth::Eight);
    workspace::clipped::<u16>(host, BitDepth::Ten);
}
