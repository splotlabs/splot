// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Steady-state allocation and bounded memory checks for atlas presentation filters.

mod common;

use common::stream_decode_with_settings;
use splot_decode::{
    AtlasCompositor, AtlasResamplingFilter as F, DecodeLimitThreshold, DecodeLimits,
    DecoderSettings, Picture, ResamplingFunction, ThreadCount,
};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

#[test]
fn warmed_atlas_composition_performs_zero_allocations_across_all_filters() {
    let set = DecoderSettings::default().with_threads(ThreadCount::from(1usize));
    let p8 = stream_decode_with_settings(
        include_bytes!("../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"),
        &set,
    )
    .unwrap();
    let p10 = stream_decode_with_settings(
        include_bytes!("../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-10bit.obu"),
        &set,
    )
    .unwrap();
    let budget: u64 = 256 * 1024;
    let lim =
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(budget));
    for (label, pics) in [("8bit", &p8), ("10bit", &p10)] {
        let mut groups: Vec<(i64, Vec<&Picture>)> = Vec::new();
        for p in pics {
            let pts = p.props().pts;
            if let Some((_, list)) = groups.iter_mut().find(|(g, _)| *g == pts) {
                list.push(p);
            } else {
                groups.push((pts, vec![p]));
            }
        }
        assert!(groups.len() >= 2, "{label}");
        for f in [
            F::NEAREST,
            F::BILINEAR,
            F::LANCZOS3,
            ResamplingFunction::Spline36.into(),
        ] {
            let tot = Region::new(ALLOCATOR);
            let mut comp = AtlasCompositor::new(lim).with_resampling_filter(f);
            for (gi, &(pts, ref grp)) in groups.iter().enumerate() {
                let lay = grp[0]
                    .atlas_associations()
                    .iter()
                    .find(|a| a.scope.is_global())
                    .and_then(|a| a.layout.as_deref())
                    .unwrap();
                let cold = Region::new(ALLOCATOR);
                let _ = comp.compose(lay, pts, grp).unwrap();
                let c = cold.change();
                let t = tot.change();
                assert!((c.bytes_allocated.saturating_sub(c.bytes_deallocated) as u64) <= budget);
                assert!((t.bytes_allocated.saturating_sub(t.bytes_deallocated) as u64) <= budget);
                for _ in 0..4 {
                    let warm = Region::new(ALLOCATOR);
                    let _ = comp.compose(lay, pts, grp).unwrap();
                    let w = warm.change();
                    assert_eq!(
                        (w.allocations, w.reallocations),
                        (0, 0),
                        "{label} {gi} {f:?}"
                    );
                }
            }
        }
    }
}
