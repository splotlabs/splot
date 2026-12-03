// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::time::{Duration, Instant};

/// Measures a warmed, single-threaded kernel. One call must perform one
/// reported unit of work and make its result observable to the optimizer.
#[cfg(test)]
pub fn measure(label: &str, mut run: impl FnMut()) {
    let filter = std::env::var("SPLOT_KERNEL").unwrap_or_default();
    if std::env::var_os("SPLOT_KERNEL_LIST").is_some() {
        if label.contains(&filter) {
            println!("{label}\tkernel case");
        }
        return;
    }
    if let Ok(value) = std::env::var("SPLOT_KERNEL_CALLS") {
        if label != filter {
            return;
        }
        let count: u32 = value
            .parse()
            .expect("SPLOT_KERNEL_CALLS must be a positive u32");
        assert!(count > 0, "SPLOT_KERNEL_CALLS must be positive");
        for _ in 0..count {
            run();
        }
        println!("{label}\tfixed calls");
        return;
    }
    if !label.contains(&filter) {
        return;
    }
    if std::env::var_os("SPLOT_KERNEL_SMOKE").is_some() {
        run();
        println!("{label}\tsmoke passed");
        return;
    }
    let mut batch = |count| {
        let start = Instant::now();
        for _ in 0..count {
            run();
        }
        start.elapsed()
    };
    let (batch_time, warmup_time) = if std::env::var_os("SPLOT_KERNEL_SCREEN").is_some() {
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
    let mut samples = [0.0; 9];
    for sample in &mut samples {
        *sample = batch(count).as_secs_f64() * 1e9 / f64::from(count);
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "{label}\t{:.2} ns/call\t[{:.2}, {:.2}]\t{count} calls/batch",
        samples[4], samples[0], samples[8]
    );
}
