// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
#[allow(
    dead_code,
    reason = "Each test executable exercises different kernel sources."
)]
pub enum KernelSource<'a> {
    GenericSimd(&'a str),
    NativeSimd(&'a str),
    Packed,
    Scalar,
    Reference,
    Control,
    Composite,
    Unknown,
}

impl<'a> KernelSource<'a> {
    pub fn generic(isa: &'a str) -> Self {
        match isa {
            "fallback" => Self::Scalar,
            "unknown" => Self::Unknown,
            _ => Self::GenericSimd(isa),
        }
    }

    fn fields(&self) -> (&str, &str) {
        match self {
            Self::GenericSimd(isa) => ("generic-simd", isa),
            Self::NativeSimd(isa) => ("native-simd", isa),
            Self::Packed => ("packed", ""),
            Self::Scalar => ("scalar", ""),
            Self::Reference => ("reference", ""),
            Self::Control => ("control", ""),
            Self::Composite => ("composite", ""),
            Self::Unknown => ("unknown", ""),
        }
    }
}

#[test]
fn generic_source_records_the_bound_level() {
    for (isa, expected) in [
        ("avx2", ("generic-simd", "avx2")),
        ("fallback", ("scalar", "")),
        ("unknown", ("unknown", "")),
    ] {
        assert_eq!(KernelSource::generic(isa).fields(), expected);
    }
}

pub struct Fixture<'a> {
    pub workload_id: &'a str,
    pub descriptor: &'a str,
    pub input_fingerprint: u64,
    pub requested_policy: &'a str,
    pub resolved_backend: &'a str,
    pub implementation: &'a str,
    pub source: KernelSource<'a>,
    pub production_dispatch: bool,
}

pub fn fingerprint(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[test]
fn fixture_fingerprint_uses_fnv1a64() {
    assert_eq!(fingerprint(*b"hello"), 0xa430_d846_80aa_bd0b);
}

fn record(label: &str, fixture: Option<&Fixture<'_>>, mode: &str, result: &str) {
    let suite = env!("CARGO_CRATE_NAME");
    let metadata = fixture.map_or_else(
        || "\t\t\tunknown\tunknown\tunknown\t".to_string(),
        |f| {
            assert!(
                !f.descriptor.contains(['\t', '\n', '\r']),
                "Use a single JSON line for the descriptor of {label}"
            );
            format!(
                "{}\t{}\tfnv1a64:{:016x}\t{}\t{}\t{}\t{}",
                f.workload_id,
                f.descriptor,
                f.input_fingerprint,
                f.requested_policy,
                f.resolved_backend,
                f.implementation,
                f.production_dispatch
            )
        },
    );
    if std::env::var("SPLOT_KERNEL_JSON").as_deref() == Ok("2") {
        let source = fixture.map_or(KernelSource::Unknown, |f| f.source);
        let (kind, isa) = source.fields();
        println!(
            "SPLOT_KERNEL_RECORD_V2\t{suite}\t{label}\t{metadata}\t{kind}\t{isa}\t{mode}\t{result}"
        );
    } else {
        println!("SPLOT_KERNEL_RECORD\t{suite}\t{label}\t{metadata}\t{mode}\t{result}");
    }
}

pub fn selected_case(label: &str) -> bool {
    let filter = std::env::var("SPLOT_KERNEL").unwrap_or_default();
    if std::env::var_os("SPLOT_KERNEL_EXACT").is_some()
        || std::env::var_os("SPLOT_KERNEL_CALLS").is_some()
    {
        label == filter
    } else {
        label.contains(&filter)
    }
}

#[allow(
    dead_code,
    reason = "This test module also builds in suites without a fixture oracle."
)]
pub fn verify_case(label: &str, fixture: &Fixture<'_>, verify: impl FnOnce()) -> bool {
    if std::env::var_os("SPLOT_KERNEL_VERIFY").is_none() || !selected_case(label) {
        return false;
    }
    assert!(
        std::env::var_os("SPLOT_KERNEL_JSON").is_some()
            && std::env::var_os("SPLOT_KERNEL_EXACT").is_some(),
        "Verification requires the exact selector and machine output"
    );
    verify();
    record(label, Some(fixture), "verify", "");
    true
}

#[allow(dead_code, reason = "Only suites with legacy cases use this helper.")]
pub fn measure(label: &str, run: impl FnMut()) {
    measure_case(label, None, run);
}

#[allow(
    dead_code,
    reason = "The test suites share this file and use different fixture types."
)]
pub fn checked_case<S: ?Sized, R>(
    label: &str,
    fixture: &Fixture<'_>,
    state: &mut S,
    mut run: impl FnMut(&mut S) -> R,
    check: impl FnOnce(&S, R),
) {
    if verify_case(label, fixture, || {
        let result = run(state);
        check(state, result);
    }) {
        return;
    }
    measure_case(label, Some(fixture), || {
        std::hint::black_box(run(std::hint::black_box(&mut *state)));
    });
}

pub fn measure_case(label: &str, fixture: Option<&Fixture<'_>>, mut run: impl FnMut()) {
    if !selected_case(label) {
        return;
    }
    let machine = std::env::var_os("SPLOT_KERNEL_JSON").is_some();
    if std::env::var_os("SPLOT_KERNEL_LIST").is_some() {
        if machine {
            record(label, fixture, "list", "");
        } else {
            println!("{label}\tkernel case");
        }
        return;
    }
    assert!(
        std::env::var_os("SPLOT_KERNEL_VERIFY").is_none(),
        "The fixture {label} has no parity check"
    );
    if let Ok(value) = std::env::var("SPLOT_KERNEL_CALLS") {
        let count: u32 = value
            .parse()
            .expect("Specify a positive u32 in SPLOT_KERNEL_CALLS");
        assert!(count > 0, "SPLOT_KERNEL_CALLS must be positive");
        for _ in 0..count {
            run();
        }
        if machine {
            record(label, fixture, "fixed", &count.to_string());
        } else {
            println!("{label}\tfixed calls");
        }
        return;
    }
    if std::env::var_os("SPLOT_KERNEL_SMOKE").is_some() {
        run();
        if machine {
            record(label, fixture, "smoke", "");
        } else {
            println!("{label}\tsmoke passed");
        }
        return;
    }
    let mut batch = |count| {
        let start = Instant::now();
        for _ in 0..count {
            run();
        }
        start.elapsed()
    };
    let screen = std::env::var_os("SPLOT_KERNEL_SCREEN").is_some();
    let (batch_time, warmup_time) = if screen {
        (Duration::from_micros(100), Duration::from_millis(1))
    } else {
        (Duration::from_millis(5), Duration::from_millis(30))
    };
    let mut count = 1u32;
    while batch(count) < batch_time && count < 1 << 28 {
        count *= 2;
    }
    let warmup = Instant::now();
    while warmup.elapsed() < warmup_time {
        batch(count);
    }
    let samples: [Duration; 9] = std::array::from_fn(|_| batch(count));
    if machine {
        let nanos = samples.map(|sample| sample.as_nanos());
        record(
            label,
            fixture,
            if screen { "screen" } else { "time" },
            &format!("{count}\t{nanos:?}"),
        );
    } else {
        let mut samples = samples.map(|sample| sample.as_secs_f64() * 1e9 / f64::from(count));
        samples.sort_by(f64::total_cmp);
        println!(
            "{label}\t{:.2} ns/call\t[{:.2}, {:.2}]\t{count} calls/batch",
            samples[4], samples[0], samples[8]
        );
    }
}
