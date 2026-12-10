// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{ccso, gdf, samples};
use super::*;

pub(super) fn register(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    temporal(depth, &source[..256], &prediction[..256]);
    let (reference, center) = (samples(256, depth, 17), samples(256, depth, 72));
    restoration(depth, &source[..256], &reference, &center);
}

fn temporal(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let errors = std::array::from_fn(|i| u32::from(source[i]));
    let distances = std::array::from_fn(|i| u32::from(prediction[i]));
    let mixed = std::array::from_fn(|i| [16, 20, 40, 72][i % 4]);
    for (name, err, dist) in [
        ("tf_weights", errors, distances),
        ("tf_weights/clamped", [250; 16], [250; 16]),
        ("tf_weights/mixed", errors, mixed),
    ] {
        let initial = || [u32::MAX; 17];
        let case = Workload::new(
            depth,
            name,
            "temporal-weights",
            format_args!(
                r#""quadrants":16,"decay":240,"sample_bytes":4,"guard":{}"#,
                u32::MAX
            ),
            || {
                fingerprint(
                    err.into_iter()
                        .chain(dist)
                        .chain(initial())
                        .flat_map(u32::to_le_bytes),
                )
            },
        );
        pair!(case, "encoder-temporal-weights", initial, |kernel, dst| {
            kernel.tf_weights(
                black_box(&err),
                black_box(&dist),
                240,
                (&mut dst[..16]).try_into().unwrap(),
            );
        });
    }
    for (suffix, len, base) in [
        ("", 256, 0),
        ("/4", 4, 0),
        ("/68", 68, 0),
        ("/row", 16, 0),
        ("/7", 7, 0),
        ("/8", 8, 0),
        ("/9", 9, 0),
        ("/68/reused", 68, 1024),
    ] {
        let name = format!("tf_accumulate{suffix}");
        let row = &source[..len];
        let initial = || vec![u32::MAX; len + 1];
        let restore = |out: &mut Vec<u32>| out[..len].fill(base);
        let fields = format!(
            r#""samples":{len},"sample_bytes":2,"output_sample_bytes":4,"guard":{},"initial_sum":{base},"seed":1"#,
            u32::MAX
        );
        let case = Workload::new(
            depth,
            &name,
            "temporal-accumulate",
            format_args!(
                r#"{fields},"weight":231,"pixels_per_call":{len},"copy_control":"encode/{}/{name}/restore""#,
                depth.bits()
            ),
            || {
                fingerprint(
                    row.iter().flat_map(|x| x.to_le_bytes()).chain(
                        initial()
                            .into_iter()
                            .chain([base])
                            .flat_map(u32::to_le_bytes),
                    ),
                )
            },
        );
        pair!(
            case,
            "encoder-temporal-accumulate",
            initial,
            |kernel, dst| {
                restore(dst);
                kernel.tf_accumulate(black_box(row), 231, &mut dst[..len]);
            }
        );
        let restore_case = Workload::new(
            depth,
            &format!("{name}/restore"),
            "restore-temporal-accumulator",
            format_args!(r#"{fields},"mutable_state":"copy-only""#),
            || {
                fingerprint(
                    initial()
                        .into_iter()
                        .chain([base])
                        .flat_map(u32::to_le_bytes),
                )
            },
        );
        restore_case.variant(
            "",
            Implementation::new("copy-only", KernelSource::Control),
            initial,
            restore,
            |dst| {
                for value in &mut dst[..len] {
                    *value = base;
                }
            },
        );
    }
    for (suffix, len, count) in [
        ("", 16, 2281),
        ("/4", 4, 2281),
        ("/64", 64, 2281),
        ("/68", 68, 2281),
        ("/7", 7, 17),
        ("/8", 8, 31),
        ("/9", 9, 127),
    ] {
        let row: Vec<_> = source[..len]
            .iter()
            .map(|&x| u32::from(x) * count)
            .collect();
        let initial = || vec![u16::MAX; len + 1];
        let case = Workload::new(
            depth,
            &format!("tf_normalize{suffix}"),
            "temporal-normalize",
            format_args!(
                r#""samples":{len},"count":{count},"sample_bytes":4,"output_sample_bytes":2,"guard":{},"pixels_per_call":{len},"seed":1"#,
                u16::MAX
            ),
            || {
                fingerprint(
                    row.iter()
                        .copied()
                        .flat_map(u32::to_le_bytes)
                        .chain(initial().into_iter().flat_map(u16::to_le_bytes)),
                )
            },
        );
        pair!(
            case,
            "encoder-temporal-normalize",
            initial,
            |kernel, dst| {
                kernel.tf_normalize(black_box(&row), count, &mut dst[..len]);
            }
        );
    }
}

fn restoration(depth: BitDepth, source: &[u16], reference: &[u16], center: &[u16]) {
    let flat = [depth.max_sample() / 2; 17];
    let bits = u32::from(depth.bits());
    for (width, suffix, sparse) in [
        (256, "", false),
        (72, "/72", false),
        (36, "/36", false),
        (4, "/4", false),
        (8, "/8", false),
        (15, "/15", false),
        (16, "/16", false),
        (17, "/17", false),
        (17, "/17/single-class", true),
    ] {
        let (a, b, c) = if sparse {
            (&flat[..], &flat[..], &flat[..])
        } else {
            (source, reference, center)
        };
        let row = ccso::CcsoRow {
            center: &a[..width],
            tap0: &b[..width],
            tap1: &c[..width],
            source: &reference[..width],
            filtered: &source[..width],
        };
        ccso_case::<{ ccso::CLASSES }>(depth, &format!("ccso{suffix}"), row, bits - 3);
        ccso_case::<{ ccso::BO_CLASSES }>(depth, &format!("ccso_bo{suffix}"), row, bits - 6);
    }
    let errors: Vec<_> = source
        .iter()
        .zip(reference)
        .map(|(&a, &b)| a as i16 - b as i16)
        .collect();
    let extreme: Vec<_> = errors.iter().map(|x| x * 16).collect();
    for (suffix, width, row_errors) in [
        ("", 256, &errors),
        ("/5", 5, &errors),
        ("/13", 13, &errors),
        ("/7", 7, &errors),
        ("/8", 8, &errors),
        ("/9", 9, &errors),
        ("/9/clipped", 9, &extreme),
    ] {
        let (a, e, b) = (&source[..width], &row_errors[..width], &reference[..width]);
        let initial = || [91, 91, 91, 91, 91, u64::MAX];
        let restore = |dst: &mut [u64; 6]| dst[..5].fill(0);
        let name = format!("gdf{suffix}");
        let params = (12 - bits, depth.max_sample());
        let descriptor = format!(
            r#""samples":{width},"sample_bytes":2,"output_sample_bytes":8,"scales":5,"initial_value":91,"guard":{},"seeds":[1,17]"#,
            u64::MAX
        );
        let case = Workload::new(
            depth,
            &name,
            "encoder-gdf-scale-sse",
            format_args!(
                r#"{descriptor},"correction_shift":{},"sample_max":{},"pixels_per_call":{width},"copy_control":"encode/{}/{name}/restore""#,
                params.0,
                params.1,
                depth.bits()
            ),
            || {
                fingerprint(
                    a.iter()
                        .chain(b)
                        .flat_map(|x| x.to_le_bytes())
                        .chain(e.iter().flat_map(|x| x.to_le_bytes()))
                        .chain(initial().into_iter().flat_map(u64::to_le_bytes)),
                )
            },
        );
        case.variant(
            "",
            "encoder-gdf-scale-sse",
            initial,
            |dst| {
                restore(dst);
                gdf::scale_sse_simd(
                    black_box((a, e, b)),
                    params,
                    (&mut dst[..5]).try_into().unwrap(),
                );
            },
            |dst| {
                restore(dst);
                gdf::scale_sse_scalar((a, e, b), params, (&mut dst[..5]).try_into().unwrap());
            },
        );
        let control = Workload::new(
            depth,
            &format!("{name}/restore"),
            "restore-gdf-accumulator",
            format_args!(r#"{descriptor},"mutable_state":"copy-only""#),
            || fingerprint(initial().into_iter().flat_map(u64::to_le_bytes)),
        );
        control.variant(
            "",
            Implementation::new("copy-only", KernelSource::Control),
            initial,
            restore,
            |dst| dst[..5].copy_from_slice(&[0; 5]),
        );
    }
}

fn ccso_case<const N: usize>(depth: BitDepth, name: &str, row: ccso::CcsoRow<'_>, shift: u32) {
    let width = row.center.len();
    let initial = || {
        (
            ccso::CcsoStats::<N> {
                sum: [-1; N],
                count: [1; N],
            },
            u64::MAX,
        )
    };
    let restore = |(stats, _): &mut (ccso::CcsoStats<N>, u64)| {
        stats.sum.fill(0);
        stats.count.fill(0);
    };
    let state_bytes = || {
        let (stats, guard) = initial();
        stats
            .sum
            .into_iter()
            .flat_map(i64::to_le_bytes)
            .chain(stats.count.into_iter().flat_map(u32::to_le_bytes))
            .chain(guard.to_le_bytes())
    };
    let case = Workload::new(
        depth,
        name,
        "encoder-ccso-accumulate",
        format_args!(
            r#""samples":{width},"sample_bytes":2,"classes":{N},"band_shift":{shift},"quant_step":8,"pixels_per_call":{width},"copy_control":"encode/{}/{name}/restore""#,
            depth.bits()
        ),
        || {
            fingerprint(
                [row.center, row.tap0, row.tap1, row.source, row.filtered]
                    .into_iter()
                    .flatten()
                    .flat_map(|x| x.to_le_bytes())
                    .chain(state_bytes()),
            )
        },
    );
    case.variant(
        "",
        "encoder-ccso-classes-and-stats",
        initial,
        |state| {
            restore(state);
            ccso::accumulate_simd(black_box(row), 8, shift, &mut state.0);
        },
        |state| {
            restore(state);
            ccso::accumulate_scalar(row, 8, shift, &mut state.0);
        },
    );
    let reset = Workload::new(
        depth,
        &format!("{name}/restore"),
        "restore-ccso-accumulator",
        format_args!(r#""classes":{N},"mutable_state":"copy-only""#),
        || fingerprint(state_bytes()),
    );
    reset.variant(
        "",
        Implementation::new("copy-only", KernelSource::Control),
        initial,
        restore,
        |(stats, _)| {
            for value in &mut stats.sum {
                *value = 0;
            }
            for value in &mut stats.count {
                *value = 0;
            }
        },
    );
}
