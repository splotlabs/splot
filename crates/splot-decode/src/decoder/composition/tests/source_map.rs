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
