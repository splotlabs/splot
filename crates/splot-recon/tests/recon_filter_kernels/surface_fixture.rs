// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    AtlasSample, BitDepth, ResolvedBackend, black_box, check_output, kernel_timing, prime_output,
};
#[path = "../../src/atlas_nearest_route.rs"]
mod geometry;
use geometry::{NearestRoute, ShuffleSetup, nearest_route, shuffle_setup};
use kernel_timing::{Fixture, checked_case, fingerprint, selected_case};

#[expect(
    clippy::too_many_arguments,
    reason = "The fixture and its oracle share the measured state."
)]
pub(super) fn qualify<T>(
    host: ResolvedBackend,
    label: &str,
    descriptor: &str,
    input: impl IntoIterator<Item = u8>,
    implementation: &str,
    state: &mut T,
    run: impl Fn(&mut T),
    check: impl FnOnce(&T),
) {
    if !selected_case(label) {
        return;
    }
    let policy = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| "auto".into());
    let uses_simd = !matches!(implementation, "copy-only" | "atlas.nearest.native-copy");
    let actual = format!("{implementation}.{}", host.backend().kind().as_str());
    let fixture = Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint: fingerprint(input),
        requested_policy: &policy,
        resolved_backend: host.name(),
        implementation: if !uses_simd { implementation } else { &actual },
        production_dispatch: implementation != "copy-only",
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
    let implementation = match nearest_route(source_width as u32, width, step) {
        NearestRoute::Copy => "atlas.nearest.native-copy",
        NearestRoute::Unzip => "atlas.nearest.unzip",
        NearestRoute::Shuffle => {
            let width = u64::from(width);
            let delta = u64::from(step) * source_width;
            let ShuffleSetup {
                offsets,
                thresholds,
                advance,
                fraction,
            } = shuffle_setup(width, delta);
            assert_eq!(advance * width + fraction, 8 * delta);
            for (lane, (&offset, &threshold)) in offsets.iter().zip(&thresholds).enumerate() {
                let x = lane as u64 * delta;
                assert_eq!(u64::from(offset), x / width);
                assert_eq!(u64::from(threshold), width - x % width);
            }
            if fraction == 0 {
                "atlas.nearest.fixed-shuffle"
            } else {
                "atlas.nearest.phase-shuffle"
            }
        }
        NearestRoute::Gather => "atlas.nearest.gather-shuffle",
    };
    let expected: Vec<_> = (0..count)
        .map(|i| {
            let x = u64::from(first) + i as u64 * u64::from(step);
            row[(x * source_width / u64::from(width)) as usize].to_u16()
        })
        .collect();
    let guard = depth.max_sample();
    let mut out = vec![T::try_from_u16(guard).unwrap(); count + 2];
    prime_output(&mut out[1..=count], &expected);
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"source_width":{source_width},"source_offset_samples":{source_offset},"target_width":{width},"first":{first},"step":{step},"samples":{count},"output_offset_samples":1,"output_guard":{guard}}}"#,
        depth.bits()
    );
    qualify(
        host,
        label,
        &descriptor,
        sample_bytes(source),
        implementation,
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
        |out| {
            check_output(&out[1..=count], &expected);
            assert_eq!(out[0].to_u16(), guard);
            assert_eq!(out[count + 1].to_u16(), guard);
        },
    );
}
