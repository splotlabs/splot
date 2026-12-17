// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.1, D.4 and D.5 placement. D.5.1 leaves the resampler to the application.

use super::{
    AtlasComposite, AtlasCompositor, AtlasLayout, AtlasModeInfo, AtlasMultistreamSegment, E,
    Geometry, Picture, PlaneId, Result, render::visible_rect,
};

/// One nearest-neighbor input sample, relative to its visible plane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasSampleSource {
    /// Index in the picture slice passed to the compositor.
    pub picture_index: usize,
    /// Index in the layout's segment list.
    pub segment_index: usize,
    /// Horizontal sample index in the selected input plane.
    pub x: u32,
    /// Vertical sample index in the selected input plane.
    pub y: u32,
}

/// Inputs to one paint operation, including the texture when its weight is zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasSampleInputs {
    /// Texture sample on the requested plane.
    pub texture: AtlasSampleSource,
    /// Mask sample on the Y plane. Outside the mask the texture is opaque.
    pub alpha: Option<AtlasSampleSource>,
}

struct Placement {
    segment: AtlasMultistreamSegment,
    picture_index: usize,
    sizes: [[u32; 2]; 3],
}

/// Geometry for one rendered canvas. Stores at most 31 placements and no picture data.
pub struct AtlasSourceMap {
    geometry: Geometry,
    background: [u16; 3],
    placements: Vec<Placement>,
}

impl AtlasCompositor {
    /// Composes a mode 3 canvas and records its nearest-neighbor placements.
    /// Keep the input order with the map to identify the contributing pictures.
    ///
    /// # Errors
    /// Returns [`AtlasCompositionError::UnsupportedSourceMap`](super::AtlasCompositionError::UnsupportedSourceMap)
    /// for other modes or filters. Composition and allocation errors propagate.
    pub fn compose_with_sources(
        &mut self,
        layout: &AtlasLayout,
        pts: i64,
        pictures: &[&Picture],
    ) -> Result<(AtlasComposite<'_>, AtlasSourceMap)> {
        if !matches!(layout.atlas.mode_info, AtlasModeInfo::Multistream(_)) {
            return Err(E::UnsupportedSourceMap);
        }
        self.compose_with_inputs(layout, pts, pictures)
    }

    /// Composes a mode 3 or 4 canvas and maps its texture and alpha inputs.
    /// Keep the original picture order to read the samples returned by [`AtlasSourceMap::inputs`].
    ///
    /// # Errors
    /// Rejects filters other than nearest neighbor. Composition and allocation errors propagate.
    pub fn compose_with_inputs(
        &mut self,
        layout: &AtlasLayout,
        pts: i64,
        pictures: &[&Picture],
    ) -> Result<(AtlasComposite<'_>, AtlasSourceMap)> {
        let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) =
            &layout.atlas.mode_info
        else {
            return Err(E::UnsupportedSourceMap);
        };
        if !self.resampling_filter().is_nearest() {
            return Err(E::UnsupportedSourceMap);
        }
        let canvas = self.compose(layout, pts, pictures)?;
        let mut placements = Vec::new();
        placements
            .try_reserve_exact(info.segments.len())
            .map_err(|_| E::Allocation)?;
        for &segment in &info.segments {
            let id = segment.input_stream_id;
            let (picture_index, picture) = pictures
                .iter()
                .enumerate()
                .find(|(_, p)| p.extended_layer_id().get() == id)
                .ok_or(E::MissingPicture(id))?;
            let mut sizes = [[0; 2]; 3];
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                if segment.alpha_segment_flag && plane != PlaneId::Y {
                    continue;
                }
                let rect = visible_rect(picture.plane(plane).ok_or(E::IncompatibleFormat)?);
                sizes[plane.index()] = [
                    u32::try_from(rect.width()).map_err(|_| E::InvalidLayout)?,
                    u32::try_from(rect.height()).map_err(|_| E::InvalidLayout)?,
                ];
            }
            placements.push(Placement {
                segment,
                picture_index,
                sizes,
            });
        }
        let geometry = canvas.geometry;
        Ok((
            canvas,
            AtlasSourceMap {
                geometry,
                background: super::render::background(info.background, geometry.depth),
                placements,
            },
        ))
    }
}

impl AtlasSourceMap {
    /// Returns the initial canvas value on this plane before any textures are painted.
    #[must_use]
    pub fn background(&self, plane: PlaneId) -> u16 {
        self.background[plane.index()]
    }

    /// Returns the last segment painted at this plane coordinate, or `None` for background.
    /// Clipped segments keep the scale of the full rectangle.
    ///
    /// # Errors
    /// Rejects coordinates outside the plane and blended samples. Use [`Self::inputs`] for blends.
    pub fn source(&self, plane: PlaneId, x: u32, y: u32) -> Result<Option<AtlasSampleSource>> {
        match self.inputs(plane, x, y)?.next() {
            Some(AtlasSampleInputs {
                texture,
                alpha: None,
            }) => Ok(Some(texture)),
            Some(_) => Err(E::UnsupportedSourceMap),
            None => Ok(None),
        }
    }

    /// Returns paint operations from front to back through the first opaque texture.
    /// An empty iterator means background. If all operations have masks, the bottom
    /// texture blends over the [background](Self::background). The mask denominator
    /// is 2 to the power of its bit depth. Chroma uses the unshifted luma origin (D.5).
    ///
    /// # Errors
    /// Returns an error for coordinates outside the requested plane.
    pub fn inputs(
        &self,
        plane: PlaneId,
        x: u32,
        y: u32,
    ) -> Result<impl Iterator<Item = AtlasSampleInputs> + '_> {
        let [width, height] = self.geometry.plane_size(plane);
        if x >= width || y >= height {
            return Err(E::SampleOutOfBounds);
        }
        let mut segments = (0..self.placements.len()).rev();
        let mut opaque = false;
        Ok(std::iter::from_fn(move || {
            if opaque {
                return None;
            }
            for index in segments.by_ref() {
                let seg = &self.placements[index].segment;
                if seg.alpha_segment_flag {
                    continue;
                }
                let Some(texture) = self.at(index, plane, x, y) else {
                    continue;
                };
                let alpha = index.checked_sub(1).and_then(|mask| {
                    if !self.placements[mask].segment.alpha_segment_flag {
                        return None;
                    }
                    let ext = self.geometry.plane_extent(seg, plane);
                    let luma = |pos, origin, shift| origin + ((pos - (origin >> shift)) << shift);
                    self.at(
                        mask,
                        PlaneId::Y,
                        luma(x, seg.top_left_pos_x, ext.sx),
                        luma(y, seg.top_left_pos_y, ext.sy),
                    )
                });
                opaque = alpha.is_none();
                return Some(AtlasSampleInputs { texture, alpha });
            }
            None
        }))
    }

    fn at(
        &self,
        segment_index: usize,
        plane: PlaneId,
        x: u32,
        y: u32,
    ) -> Option<AtlasSampleSource> {
        let placement = &self.placements[segment_index];
        let seg = &placement.segment;
        let ext = self.geometry.plane_extent(seg, plane);
        let dx = x.checked_sub(seg.top_left_pos_x >> ext.sx)?;
        let dy = y.checked_sub(seg.top_left_pos_y >> ext.sy)?;
        if dx >= ext.vis_w || dy >= ext.vis_h {
            return None;
        }
        let [w, h] = placement.sizes[plane.index()];
        Some(AtlasSampleSource {
            picture_index: placement.picture_index,
            segment_index,
            x: (u64::from(dx) * u64::from(w) / u64::from(ext.full_w)) as u32,
            y: (u64::from(dy) * u64::from(h) / u64::from(ext.full_h)) as u32,
        })
    }
}

#[cfg(test)]
#[test]
fn chroma_uses_the_odd_texture_origin_and_stops_at_the_first_opaque_layer() {
    use super::{BitDepth, DecodeLimits, PixelFormat};
    let place = |id, alpha_segment_flag, origin| Placement {
        segment: AtlasMultistreamSegment {
            input_stream_id: id,
            top_left_pos_x: origin,
            top_left_pos_y: origin,
            width: 8,
            height: 8,
            alpha_segment_flag,
        },
        picture_index: usize::from(id),
        sizes: [[8, 8], [4, 4], [4, 4]],
    };
    let map = AtlasSourceMap {
        geometry: Geometry::new(
            [10, 10],
            PixelFormat::Yuv420,
            BitDepth::Eight,
            DecodeLimits::default(),
            true,
        )
        .unwrap(),
        background: [16, 128, 128],
        placements: vec![
            place(0, false, 0),
            place(1, false, 0),
            place(2, true, 3),
            place(3, false, 1),
        ],
    };
    let mut inputs = map.inputs(PlaneId::V, 1, 2).unwrap();
    let front = inputs.next().unwrap();
    assert_eq!(front.texture.segment_index, 3);
    let mask = front.alpha.unwrap();
    assert_eq!((mask.segment_index, mask.x, mask.y), (2, 0, 2));
    assert_eq!(inputs.next().unwrap().texture.segment_index, 1);
    assert!(inputs.next().is_none());
    assert_eq!(map.inputs(PlaneId::V, 0, 0).unwrap().count(), 1);
}
