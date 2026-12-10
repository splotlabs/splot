// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{ATLAS_ALPHA_8, ATLAS_SIDE_BY_SIDE_10, decode_atlas_fixture};
use crate::kernel_timing::{
    Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case,
};
use crate::{
    AtlasComposite, AtlasCompositor, AtlasLayout, BitDepth, DecodeLimits, Picture, PictureSamples,
    PlaneId,
};
use std::hint::black_box;

#[path = "../../../../tests/common/sha256.rs"]
mod sha256;

fn compose(
    compositor: &mut AtlasCompositor,
    groups: &[(&AtlasLayout, [&Picture; 2])],
    mut read: impl for<'a> FnMut(AtlasComposite<'a>),
) {
    for &(layout, pictures) in groups {
        let pts = pictures[0].props().pts;
        read(compositor.compose(layout, pts, &pictures).unwrap());
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_atlas_compositor() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    for (id, depth, frames, stream, sha) in [
        (
            "atlas_compose/8bit/144x64/alpha-paired",
            BitDepth::Eight,
            4,
            ATLAS_ALPHA_8,
            "20a8e51779232b000421884c4b7e4b8f8fa74780d7c1fa93f9f1259dfe159d2d",
        ),
        (
            "atlas_compose/10bit/144x64/side-by-side",
            BitDepth::Ten,
            10,
            ATLAS_SIDE_BY_SIDE_10,
            "748bcce6e28d05c5bd9348e5dc37a159dd324eeeaca674c45f2d9d88a599c313",
        ),
    ] {
        if !selected_case(id) {
            continue;
        }
        let pictures = decode_atlas_fixture(stream, policy);
        assert_eq!(pictures.len(), 2 * frames);
        let mut by_pts: Vec<(i64, Vec<&Picture>)> = Vec::new();
        for picture in &pictures {
            let pts = picture.props().pts;
            if let Some((_, pair)) = by_pts.iter_mut().find(|(group_pts, _)| *group_pts == pts) {
                pair.push(picture);
            } else {
                by_pts.push((pts, vec![picture]));
            }
        }
        let groups: Vec<_> = by_pts
            .into_iter()
            .map(|(_, pair)| {
                let mut pair: [&Picture; 2] = pair.try_into().unwrap();
                pair.sort_unstable_by_key(|picture| picture.extended_layer_id().get());
                let layout = pair[0]
                    .atlas_associations()
                    .iter()
                    .find(|a| a.scope.is_global())
                    .and_then(|a| a.layout.as_deref())
                    .unwrap();
                (layout, pair)
            })
            .collect();
        assert_eq!(groups.len(), frames);

        let mut input = stream.to_vec();
        for picture in groups.iter().flat_map(|(_, pair)| pair) {
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V]
                .into_iter()
                .filter_map(|plane| picture.plane(plane))
            {
                match plane {
                    PictureSamples::Eight(view) => {
                        splot_recon::write_visible_plane(BitDepth::Eight, view, &mut input)
                            .unwrap();
                    }
                    PictureSamples::Ten(view) => {
                        splot_recon::write_visible_plane(BitDepth::Ten, view, &mut input).unwrap();
                    }
                }
            }
        }
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[144,64],"pixel_format":"420","pictures_per_call":{frames},"pixels_per_call":{},"filter":"nearest","storage":"warm"}}"#,
            depth.bits(),
            frames * 144 * 64,
        );
        let fixture = Fixture {
            workload_id: id,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(input),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: "atlas.compose.nearest",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let mut compositor = AtlasCompositor::new(DecodeLimits::default());
        compose(&mut compositor, &groups, |_| {});
        if verify_case(id, &fixture, || {
            let mut raw = Vec::new();
            compose(&mut compositor, &groups, |output| {
                assert_eq!(
                    (output.width(), output.height(), output.bit_depth()),
                    (144, 64, depth)
                );
                output.write_raw(&mut raw).unwrap();
            });
            assert_eq!(
                raw.len(),
                frames * 144 * 64 * 3 / if depth == BitDepth::Eight { 2 } else { 1 }
            );
            assert_eq!(sha256::sha256_hex(&raw), sha);
        }) {
            continue;
        }
        measure_case(id, &fixture, || {
            compose(black_box(&mut compositor), black_box(&groups), |output| {
                black_box(output);
            });
        });
    }
}
