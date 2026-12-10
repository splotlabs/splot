// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{AtlasSample, BitDepth, ResolvedBackend, black_box, kernel_timing, prime_output};
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

#[expect(
    clippy::too_many_arguments,
    reason = "The fixture and its oracle share the measured state."
)]
pub(super) fn qualify<T>(
    host: ResolvedBackend,
    label: &str,
    descriptor: &str,
    input: impl IntoIterator<Item = u8>,
    (implementation, source, production_dispatch): (&str, KernelSource<'_>, bool),
    state: &mut T,
    run: impl Fn(&mut T),
    check: impl FnOnce(&T),
) {
    if !selected_case(label) {
        return;
    }
    let (policy, _) = super::common::policy_and_backend();
    let actual = format!("{implementation}.{}", host.backend().kind().as_str());
    let fixture = Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint: fingerprint(input),
        requested_policy: policy.as_str(),
        resolved_backend: host.name(),
        implementation: if matches!(source, KernelSource::Control) {
            implementation
        } else {
            &actual
        },
        source,
        production_dispatch,
    };
    checked_case(label, &fixture, state, run, |state, ()| check(state));
}

pub(super) fn sample_bytes<T: splot_recon::ReconSample>(
    samples: &[T],
) -> impl Iterator<Item = u8> + '_ {
    samples
        .iter()
        .flat_map(|sample| sample.to_u16().to_le_bytes())
}

pub(super) fn guarded_rows<T: splot_recon::ReconSample>(
    expected: &[u16],
    width: usize,
    stride: usize,
    guard: u16,
) -> Vec<T> {
    assert!(width > 0 && width <= stride && expected.len().is_multiple_of(width));
    let end = stride * (expected.len() / width) + 1;
    let mut out = vec![T::try_from_u16(guard).unwrap(); end + 1];
    let output_rows = out[1..end].chunks_exact_mut(stride);
    for (row, want) in output_rows.zip(expected.chunks_exact(width)) {
        prime_output(&mut row[..width], want);
    }
    out
}

pub(super) fn check_guarded_rows<T: splot_recon::ReconSample>(
    out: &[T],
    (width, height, stride): (usize, usize, usize),
    guard: u16,
    expected: impl Fn(usize, usize) -> u16,
) {
    assert!(width <= stride);
    let end = stride * height + 1;
    assert_eq!(out.len(), end + 1);
    assert_eq!([out[0].to_u16(), out[end].to_u16()], [guard; 2]);
    for (y, row) in out[1..end].chunks_exact(stride).enumerate() {
        for (x, sample) in row.iter().enumerate() {
            let want = if x < width { expected(x, y) } else { guard };
            assert_eq!(sample.to_u16(), want, "Sample ({x}, {y})");
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Pass the atlas row geometry without changing the production API."
)]
pub(super) fn nearest<T: AtlasSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    label: &str,
    source: &[T],
    source_offset: usize,
    width: u32,
    first: u32,
    step: u32,
    count: usize,
) {
    if !selected_case(label) {
        return;
    }
    let row = &source[source_offset..];
    let source_width = row.len() as u64;
    let expected: Vec<_> = (0..count)
        .map(|i| {
            let x = u64::from(first) + i as u64 * u64::from(step);
            row[(x * source_width / u64::from(width)) as usize].to_u16()
        })
        .collect();
    let guard = depth.max_sample();
    let mut out = guarded_rows::<T>(&expected, count, count, guard);
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"source_width":{source_width},"source_offset_samples":{source_offset},"target_width":{width},"first":{first},"step":{step},"samples":{count},"pixels_per_call":{count},"output_offset_samples":1,"output_guard":{guard}}}"#,
        depth.bits()
    );
    qualify(
        host,
        label,
        &descriptor,
        sample_bytes(source),
        ("atlas.nearest-row", KernelSource::Composite, true),
        &mut out,
        |out| {
            T::nearest_atlas_row(
                host.backend(),
                &mut out[1..=count],
                black_box(row),
                width,
                first,
                step == 2,
            )
            .unwrap();
        },
        |out| check_guarded_rows(out, (count, 1, count), guard, |x, _| expected[x]),
    );
}
