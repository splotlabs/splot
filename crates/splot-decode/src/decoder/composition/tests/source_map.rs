// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const SIDE_8: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-atlas-multistream-side-by-side-8bit.obu"
);

fn sample(samples: PictureSamples<'_>, x: u32, y: u32) -> u16 {
    fn at<T: ReconSample>(plane: PlaneRef<'_, T>, x: u32, y: u32) -> T {
        let rect = plane.visible_rect();
        plane.samples()[(rect.y() + y as usize) * plane.stride_samples() + rect.x() + x as usize]
    }
    match samples {
        PictureSamples::Eight(s) => u16::from(at(s, x, y)),
        PictureSamples::Ten(s) => at(s, x, y),
    }
}

#[test]
fn nearest_sources_follow_placement_and_survive_canvas_reuse() {
    use PlaneId::{U, V, Y};
    for (bytes, key) in [(SIDE_8, 2), (ATLAS_SIDE_BY_SIDE_10, 5)] {
        let pictures = decode_atlas_fixture(bytes, SimdPolicy::Auto);
        let mut comp = AtlasCompositor::new(DecodeLimits::default());
        let (_, first) = comp
            .compose_with_sources(
                global_layout(&pictures[0]),
                0,
                &[&pictures[0], &pictures[1]],
            )
            .unwrap();
        let second = &pictures[2 * key..];
        let layout = global_layout(&second[0]);
        let inputs = [&second[1], &second[0]];
        let pts = inputs[0].props().pts;
        let (canvas, map) = comp.compose_with_sources(layout, pts, &inputs).unwrap();
        assert_eq!(first.source(Y, 63, 0).unwrap().unwrap().picture_index, 0);
        assert_eq!(first.source(Y, 64, 0).unwrap().unwrap().picture_index, 1);
        assert_eq!(map.source(Y, 3, 2).unwrap(), None);
        assert_eq!(map.source(U, 2, 0).unwrap(), None);
        assert!(matches!(map.source(Y, 144, 0), Err(E::SampleOutOfBounds)));
        assert!(matches!(map.source(V, 0, 32), Err(E::SampleOutOfBounds)));
        for (plane, x, y, segment, sx, sy) in [
            (Y, 4, 2, 0, 0, 0),
            (Y, 81, 63, 0, 56, 61),
            (Y, 82, 7, 0, 56, 5),
            (Y, 82, 8, 1, 0, 0),
            (Y, 143, 63, 1, 71, 55),
            (U, 41, 4, 1, 0, 0),
            (V, 71, 31, 1, 35, 27),
        ] {
            let origin = map.source(plane, x, y).unwrap().unwrap();
            assert_eq!(
                origin,
                AtlasSampleSource {
                    picture_index: 1 - segment,
                    segment_index: segment,
                    x: sx,
                    y: sy,
                }
            );
            assert_eq!(
                sample(canvas.plane(plane).unwrap(), x, y),
                sample(inputs[origin.picture_index].plane(plane).unwrap(), sx, sy)
            );
        }
        assert!(matches!(
            comp.compose_with_sources(layout, pts, &inputs[..1]),
            Err(E::MissingPicture(_))
        ));
        comp.set_resampling_filter(F::BILINEAR);
        assert!(matches!(
            comp.compose_with_sources(layout, pts, &inputs),
            Err(E::UnsupportedSourceMap)
        ));
    }
}

#[test]
fn alpha_has_no_single_source_map() {
    let pics = decode_atlas_fixture(ATLAS_ALPHA_8, SimdPolicy::Auto);
    let mut comp = AtlasCompositor::new(DecodeLimits::default());
    assert!(matches!(
        comp.compose_with_sources(global_layout(&pics[0]), 0, &[&pics[0], &pics[1]]),
        Err(E::UnsupportedSourceMap)
    ));
}

#[test]
fn alpha_inputs_match_avm_samples_across_layout_changes() {
    use PlaneId::{U, V, Y};
    let ten = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-10bit.obu"
    );
    for (depth, bytes, key) in [(0, ATLAS_ALPHA_8, 2), (1, ten.as_slice(), 5)] {
        let mut pics = decode_atlas_fixture(bytes, SimdPolicy::Auto);
        pics.sort_by_key(|p| (p.props().pts, p.extended_layer_id().get()));
        assert_eq!(pics.len(), key * 4);
        let mut comp = AtlasCompositor::new(DecodeLimits::default());
        for (frame, pair) in pics.chunks_exact(2).enumerate() {
            let layout = global_layout(&pair[0]);
            let pts = pair[0].props().pts;
            let expected = compose_raw(&mut comp, layout, pair);
            let inputs = [&pair[1], &pair[0]];
            let (canvas, map) = comp.compose_with_inputs(layout, pts, &inputs).unwrap();
            let mut raw = Vec::new();
            canvas.write_raw(pair[0].simd_backend(), &mut raw).unwrap();
            assert_eq!(raw, expected);
            assert!(map.inputs(U, 1, 0).unwrap().next().is_none());
            assert_eq!(map.background(U), sample(canvas.plane(U).unwrap(), 1, 0));
            assert!(matches!(map.inputs(V, 72, 0), Err(E::SampleOutOfBounds)));
            if frame != 0 && frame != key {
                continue;
            }
            let check = |plane, x, y, tex, mask| {
                let mut layers = map.inputs(plane, x, y).unwrap();
                let input = layers.next().unwrap();
                assert!(layers.next().is_none());
                let read = |s: AtlasSampleSource, p, index| {
                    assert_eq!((s.segment_index, s.picture_index), (index, 1 - index));
                    (
                        s.x,
                        s.y,
                        sample(inputs[s.picture_index].plane(p).unwrap(), s.x, s.y),
                    )
                };
                assert_eq!(read(input.texture, plane, 1), tex);
                assert_eq!(input.alpha.map(|s| read(s, Y, 0)), mask);
                if mask.is_some() {
                    assert!(matches!(
                        map.source(plane, x, y),
                        Err(E::UnsupportedSourceMap)
                    ));
                } else {
                    assert_eq!(map.source(plane, x, y).unwrap(), Some(input.texture));
                }
            };
            if frame == 0 {
                check(Y, 12, 2, (0, 0, [83, 404][depth]), None);
                check(
                    Y,
                    20,
                    8,
                    (6, 6, [202, 740][depth]),
                    Some((0, 0, [42, 304][depth])),
                );
                check(
                    V,
                    41,
                    19,
                    (28, 18, [212, 823][depth]),
                    Some((62, 40, [227, 912][depth])),
                );
                if depth == 0 {
                    check(Y, 26, 33, (11, 31, 50), Some((6, 33, 0)));
                } else {
                    check(Y, 45, 55, (26, 53, 811), Some((25, 62, 0)));
                }
                continue;
            }
            check(
                U,
                54,
                26,
                (22, 24, [72, 163][depth]),
                Some((56, 48, [91, 71][depth])),
            );
            check(V, 71, 31, (34, 29, [7, 966][depth]), None);
            assert!(matches!(
                comp.compose_with_inputs(global_layout(&pics[0]), pts, &inputs),
                Err(E::StaleLayout(_))
            ));
            assert!(matches!(
                comp.compose_with_inputs(layout, pts, &inputs[..1]),
                Err(E::MissingPicture(_))
            ));
        }
    }
}
