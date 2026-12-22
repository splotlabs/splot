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
use splot_recon::write_visible_plane;
use std::hint::black_box;

fn compose(
    c: &mut AtlasCompositor,
    gs: &[(&AtlasLayout, [&Picture; 2])],
    mut r: impl for<'a> FnMut(AtlasComposite<'a>),
) {
    for &(l, ps) in gs {
        r(c.compose(l, ps[0].props().pts, &ps).unwrap());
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
        let pics = decode_atlas_fixture(stream, policy);
        assert_eq!(pics.len(), 2 * frames);
        let mut by_pts: Vec<(i64, Vec<&Picture>)> = Vec::new();
        for p in &pics {
            let pts = p.props().pts;
            if let Some((_, pair)) = by_pts.iter_mut().find(|(g, _)| *g == pts) {
                pair.push(p);
            } else {
                by_pts.push((pts, vec![p]));
            }
        }
        let groups: Vec<_> = by_pts
            .into_iter()
            .map(|(_, pair)| {
                let mut pair: [&Picture; 2] = pair.try_into().unwrap();
                pair.sort_unstable_by_key(|p| p.extended_layer_id().get());
                (super::global_layout(pair[0]), pair)
            })
            .collect();
        assert_eq!(groups.len(), frames);
        let mut input = stream.to_vec();
        for p in groups.iter().flat_map(|(_, pair)| pair) {
            for pl in [PlaneId::Y, PlaneId::U, PlaneId::V]
                .into_iter()
                .filter_map(|pl| p.plane(pl))
            {
                match pl {
                    PictureSamples::Eight(v) => {
                        write_visible_plane(resolved, BitDepth::Eight, v, &mut input).unwrap();
                    }
                    PictureSamples::Ten(v) => {
                        write_visible_plane(resolved, BitDepth::Ten, v, &mut input).unwrap();
                    }
                }
            }
        }
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[144,64],"pixel_format":"420","pictures_per_call":{frames},"pixels_per_call":{},"filter":"nearest","storage":"warm"}}"#,
            depth.bits(),
            frames * 144 * 64,
        );
        let fx = Fixture {
            workload_id: id,
            descriptor: &desc,
            input_fingerprint: fingerprint(input),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: "atlas.compose.nearest",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let mut comp = AtlasCompositor::new(DecodeLimits::default());
        compose(&mut comp, &groups, |_| {});
        if verify_case(id, &fx, || {
            let mut raw = Vec::new();
            compose(&mut comp, &groups, |o| {
                assert_eq!((o.width(), o.height(), o.bit_depth()), (144, 64, depth));
                o.write_raw(resolved, &mut raw).unwrap();
            });
            assert_eq!(
                raw.len(),
                frames * 144 * 64 * 3 / if depth == BitDepth::Eight { 2 } else { 1 }
            );
            assert_eq!(crate::test_support::sha256::sha256_hex(&raw), sha);
        }) {
            continue;
        }
        measure_case(id, &fx, || {
            compose(black_box(&mut comp), black_box(&groups), |o| {
                black_box(o);
            });
        });
    }
}
