// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Steady-state allocation and bounded memory checks for atlas presentation filters.

#![expect(clippy::unwrap_used)]

use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    AtlasCompositor, AtlasLayout, AtlasResamplingFilter, DataProps, DecodeLimitThreshold,
    DecodeLimits, Decoder, DecoderSettings, Picture, ResamplingFunction, SendStatus, ThreadCount,
};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

const ALPHA_8: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu");
const ALPHA_10: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-10bit.obu");

fn decode_stream(bytes: &[u8]) -> Vec<Picture> {
    let mut decoder =
        Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1usize))).unwrap();
    let mut units = TemporalUnitReader::new(bytes);
    let mut pics = Vec::new();
    let mut pts = 0i64;
    while let Some(unit) = units.next_temporal_unit().unwrap() {
        let props = DataProps::default().with_pts(pts);
        pts += 1;
        while decoder.send_data(unit.bytes, props).unwrap() == SendStatus::Full {
            while let Some(p) = decoder.get_picture().unwrap() {
                pics.push(p);
            }
        }
        while let Some(p) = decoder.get_picture().unwrap() {
            pics.push(p);
        }
    }
    decoder.drain();
    while let Some(p) = decoder.get_picture().unwrap() {
        pics.push(p);
    }
    pics
}

fn first_layout(picture: &Picture) -> &AtlasLayout {
    picture
        .atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_deref())
        .unwrap()
}

fn group_by_pts(pics: &[Picture]) -> Vec<(i64, Vec<&Picture>)> {
    let mut groups: Vec<(i64, Vec<&Picture>)> = Vec::new();
    for pic in pics {
        let pts = pic.props().pts;
        if let Some((_, list)) = groups.iter_mut().find(|(p, _)| *p == pts) {
            list.push(pic);
        } else {
            groups.push((pts, vec![pic]));
        }
    }
    groups
}

#[test]
fn warmed_atlas_composition_performs_zero_allocations_across_all_filters() {
    let pics8 = decode_stream(ALPHA_8);
    let pics10 = decode_stream(ALPHA_10);
    let budget_bytes: u64 = 256 * 1024;
    let limits = DecodeLimits::default()
        .with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(budget_bytes));

    for (label, pics) in [("8bit", &pics8), ("10bit", &pics10)] {
        let groups = group_by_pts(pics);
        assert!(
            groups.len() >= 2,
            "{label} fixture must cover multiple layouts"
        );
        for filter in [
            AtlasResamplingFilter::NEAREST,
            AtlasResamplingFilter::BILINEAR,
            AtlasResamplingFilter::LANCZOS3,
            ResamplingFunction::Spline36.into(),
        ] {
            let total_region = Region::new(ALLOCATOR);
            let mut compositor = AtlasCompositor::new(limits).with_resampling_filter(filter);
            for (group_idx, &(pts, ref group)) in groups.iter().enumerate() {
                let layout = first_layout(group[0]);

                let cold_region = Region::new(ALLOCATOR);
                let _ = compositor.compose(layout, pts, group).unwrap();
                let cold = cold_region.change();
                let retained = cold.bytes_allocated.saturating_sub(cold.bytes_deallocated) as u64;
                assert!(
                    retained <= budget_bytes,
                    "{label} group {group_idx} {filter:?} retained {retained} B > budget {budget_bytes} B"
                );
                let total = total_region.change();
                let cumulative = total
                    .bytes_allocated
                    .saturating_sub(total.bytes_deallocated)
                    as u64;
                assert!(
                    cumulative <= budget_bytes,
                    "{label} group {group_idx} {filter:?} cumulative live {cumulative} B > budget {budget_bytes} B"
                );

                for _ in 0..4 {
                    let warm_region = Region::new(ALLOCATOR);
                    let _ = compositor.compose(layout, pts, group).unwrap();
                    let warm = warm_region.change();
                    assert_eq!(
                        warm.allocations, 0,
                        "{label} group {group_idx} {filter:?} warmed compose allocated {} times ({} B)",
                        warm.allocations, warm.bytes_allocated
                    );
                    assert_eq!(
                        warm.reallocations, 0,
                        "{label} group {group_idx} {filter:?} warmed compose reallocated {} times ({} B)",
                        warm.reallocations, warm.bytes_reallocated
                    );
                }
            }
        }
    }
}
