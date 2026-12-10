// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{samples, wiener};
use super::*;
use wiener::{WienerAccumulator, WienerClassAccumulator, WienerStats};

pub(super) fn register(depth: BitDepth, source: &[u16]) {
    let (reference, center) = (samples(256, depth, 17), samples(256, depth, 72));
    for (suffix, n) in [("", 256), ("/36", 36), ("/7", 7), ("/8", 8), ("/9", 9)] {
        let [a, b, c] = [&source[..n], &reference[..n], &center[..n]];
        feature_case(
            depth,
            "wiener_pair_features",
            suffix,
            &[a, b, c],
            |dst| wiener::pair_features_scalar(a, b, c, dst),
            |dst| wiener::pair_features(black_box(a), black_box(b), black_box(c), dst),
        );
        feature_case(
            depth,
            "wiener_differences",
            suffix,
            &[a, b],
            |dst| wiener::differences_scalar(a, b, dst),
            |dst| wiener::differences(black_box(a), black_box(b), dst),
        );
    }
    let stripe: Vec<_> = (0..144usize)
        .map(|i| reference[i / 72 * 64 + (i % 72).saturating_sub(4).min(63)])
        .collect();
    let [a, b, c] = [&stripe[78..142], &stripe[2..66], &stripe[4..68]];
    feature_case(
        depth,
        "wiener_pair_features",
        "/64/stripe-top",
        &[a, b, c],
        |dst| wiener::pair_features_scalar(a, b, c, dst),
        |dst| wiener::pair_features(black_box(a), black_box(b), black_box(c), dst),
    );

    let bound = 4 * u64::from(depth.max_sample()).pow(2);
    let group_budget = (i32::MAX as u64 / bound) as usize;
    let len = if depth == BitDepth::Ten {
        4096.max((group_budget + 1) * 8)
    } else {
        4096
    };
    let (a, b) = (samples(len, depth, 19), samples(len, depth, 27));
    let features: [_; 18] = std::array::from_fn(|offset| {
        a.iter()
            .cycle()
            .skip(offset)
            .zip(&b)
            .map(|(&x, &y)| i32::from(x) - i32::from(y))
            .collect::<Vec<_>>()
    });
    let target: Vec<_> = source[..256]
        .iter()
        .zip(&reference)
        .map(|(&x, &y)| i32::from(x) - i32::from(y))
        .collect();
    normal_equation::<16>(depth, "wiener_luma", &features, &target, bound);
    for (suffix, n) in [
        ("", 256),
        ("/36", 36),
        ("/4", 4),
        ("/7", 7),
        ("/8", 8),
        ("/9", 9),
    ] {
        normal_equation::<18>(
            depth,
            &format!("wiener_chroma{suffix}"),
            &features,
            &target[..n],
            bound,
        );
    }
    let target: Vec<_> = samples(len, depth, 31)
        .iter()
        .zip(&b)
        .map(|(&x, &y)| i32::from(x) - i32::from(y))
        .collect();
    if depth == BitDepth::Ten {
        for (name, groups) in [
            ("at-budget", group_budget),
            ("budget-drain", group_budget + 1),
        ] {
            normal_equation::<16>(
                depth,
                &format!("wiener_luma/{name}"),
                &features,
                &target[..groups * 8],
                bound,
            );
        }
    }
    let clustered =
        std::array::from_fn(|y| std::array::from_fn(|x| ((y / 4) * 64 + (x / 4) * 16) as u8));
    let dispersed =
        std::array::from_fn(|y| std::array::from_fn(|x| ((16 * y + x) * 149 + 13) as u8));
    class_equations(
        depth,
        "clustered",
        64,
        &features,
        &target,
        &clustered,
        bound,
    );
    class_equations(
        depth,
        "dispersed",
        64,
        &features,
        &target,
        &dispersed,
        bound,
    );
    class_equations(
        depth,
        "dispersed/partial-cell",
        63,
        &features,
        &target,
        &dispersed,
        bound,
    );
}

fn feature_case(
    depth: BitDepth,
    name: &'static str,
    suffix: &str,
    rows: &[&[u16]],
    oracle: impl Fn(&mut Vec<i32>),
    run: impl Fn(&mut Vec<i32>),
) {
    let n = rows[0].len();
    let initial = || {
        let mut out = Vec::with_capacity(256);
        out.push(i32::MAX);
        out
    };
    let case = Workload::new(
        depth,
        &format!("{name}{suffix}"),
        name,
        format_args!(
            r#""samples":{n},"sample_bytes":2,"output_sample_bytes":4,"output_capacity":256,"pattern":"{suffix}","pixels_per_call":{n}"#
        ),
        || {
            fingerprint(
                rows.iter()
                    .copied()
                    .flatten()
                    .flat_map(|x| x.to_le_bytes())
                    .chain(i32::MAX.to_le_bytes()),
            )
        },
    );
    case.checked(
        "",
        format!("encoder-{}", name.replace('_', "-")).as_str(),
        initial,
        run,
        |label, state, ()| {
            let mut expected = initial();
            let capacity = expected.capacity();
            oracle(&mut expected);
            assert_eq!(state, &expected, "{label}, feature samples");
            assert_eq!(state.capacity(), capacity, "{label}, feature capacity");
        },
    );
}

fn normal_equation<const N: usize>(
    depth: BitDepth,
    name: &str,
    features: &[Vec<i32>],
    target: &[i32],
    bound: u64,
) {
    let n = target.len();
    let features: [_; N] = std::array::from_fn(|i| &features[i][..n]);
    let dirty = || {
        let mut stats = WienerStats::new(N);
        stats.seed_fixture();
        stats
    };
    let initial = || (WienerAccumulator::<N>::new(bound), dirty());
    let input = || {
        fingerprint(
            features
                .into_iter()
                .flatten()
                .chain(target)
                .flat_map(|x| x.to_le_bytes())
                .chain([1; 3]),
        )
    };
    let fields =
        format!(r#""coefficients":{N},"product_bound":{bound},"samples":{n},"sample_bytes":4"#);
    let case = Workload::new(
        depth,
        name,
        "wiener-normal-equations",
        format_args!(
            r#"{fields},"includes_flush":true,"pixels_per_call":{n},"copy_control":"encode/{}/{name}/restore""#,
            depth.bits()
        ),
        input,
    );
    case.checked(
        "",
        "encoder-wiener-normal-equations",
        initial,
        |(acc, stats)| {
            stats.restore_fixture();
            acc.add(black_box(&features), black_box(target), stats);
            acc.flush(stats);
        },
        |label, (_, stats), ()| {
            let mut expected = WienerStats::new(N);
            wiener::accumulate_scalar(&features, target, &mut expected);
            assert_eq!(stats, &expected, "{label}, normal equations");
        },
    );
    let reset = Workload::new(
        depth,
        &format!("{name}/restore"),
        "restore-wiener-accumulator",
        format_args!(r#"{fields},"mutable_state":"copy-only""#),
        || fingerprint(dirty().fixture_bytes()),
    );
    reset.checked(
        "",
        Implementation::new("copy-only", KernelSource::Control),
        dirty,
        WienerStats::restore_fixture,
        |label, stats, ()| assert_eq!(*stats, WienerStats::new(N), "{label}, empty equations"),
    );
}

fn class_equations(
    depth: BitDepth,
    name: &str,
    width: usize,
    features: &[Vec<i32>],
    target: &[i32],
    classes: &[[u8; 16]; 16],
    bound: u64,
) {
    let count = splot_recon::PC_WIENER_LUT_CLASSES;
    let n = 16;
    let touched: std::collections::BTreeSet<_> = classes
        .as_flattened()
        .iter()
        .map(|&x| usize::from(x))
        .collect();
    let initial_stats = || {
        let mut stats = vec![WienerStats::new(n); count + 1];
        stats[count].samples = u64::MAX;
        stats
    };
    let dirty_stats = || {
        let mut stats = initial_stats();
        for &class in &touched {
            stats[class].seed_fixture();
        }
        stats
    };
    let restore = |stats: &mut Vec<WienerStats>| {
        for &class in &touched {
            stats[class].restore_fixture();
        }
    };
    let rows: [[&[i32]; 16]; 64] =
        std::array::from_fn(|y| std::array::from_fn(|i| &features[i][y * 64..][..width]));
    let initial = || {
        (
            WienerClassAccumulator::<16>::new(count, bound),
            dirty_stats(),
            Vec::with_capacity(1024),
        )
    };
    let fields = format!(
        r#""width":{width},"height":64,"stride":64,"classes":{count},"pattern":"{name}","product_bound":{bound}"#
    );
    let case = Workload::new(
        depth,
        &format!("wiener_class/{name}"),
        "wiener-class-equations",
        format_args!(
            r#"{fields},"includes_flush":true,"pixels_per_call":{},"copy_control":"encode/{}/wiener_class/{name}/restore""#,
            width * 64,
            depth.bits()
        ),
        || {
            fingerprint(
                rows.iter()
                    .flatten()
                    .copied()
                    .flatten()
                    .chain(&target[..64 * 64])
                    .flat_map(|x| x.to_le_bytes())
                    .chain(classes.as_flattened().iter().copied())
                    .chain(dirty_stats().iter().flat_map(WienerStats::fixture_bytes)),
            )
        },
    );
    case.checked(
        "",
        "encoder-wiener-class-equations",
        initial,
        |(acc, stats, storage)| {
            restore(stats);
            acc.return_fixture_storage(core::mem::take(storage));
            for (y, features) in rows.iter().enumerate() {
                acc.add(
                    black_box(features),
                    &target[y * 64..][..width],
                    &classes[y / 4],
                    stats,
                );
            }
            *storage = acc.flush(stats);
        },
        |label, (_, stats, storage), ()| {
            let mut expected = initial_stats();
            for (y, features) in rows.iter().enumerate() {
                for (cell, target) in target[y * 64..][..width].chunks(4).enumerate() {
                    let features = features.map(|f| &f[cell * 4..][..target.len()]);
                    wiener::accumulate_scalar(
                        &features,
                        target,
                        &mut expected[usize::from(classes[y / 4][cell])],
                    );
                }
            }
            assert_eq!(stats, &expected, "{label}, class equations");
            assert!(
                storage.iter().eq(touched.iter()),
                "{label}, touched classes"
            );
            assert_eq!(
                storage.capacity(),
                1024,
                "{label}, touched storage capacity"
            );
        },
    );
    let reset = Workload::new(
        depth,
        &format!("wiener_class/{name}/restore"),
        "restore-wiener-classes",
        format_args!(r#"{fields},"mutable_state":"copy-only""#),
        || fingerprint(dirty_stats().iter().flat_map(WienerStats::fixture_bytes)),
    );
    reset.checked(
        "",
        Implementation::new("copy-only", KernelSource::Control),
        dirty_stats,
        restore,
        |label, stats, ()| assert_eq!(stats, &initial_stats(), "{label}, empty classes"),
    );
}
