// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.1 and D.4 placement. D.5.1 leaves the resampler to the application.

use super::{
    AtlasComposite, AtlasCompositor, AtlasLayout, AtlasModeInfo, AtlasMultistreamSegment, E,
    Geometry, Picture, PlaneId, Result, render::visible_rect,
};

/// One nearest-neighbor input sample, relative to its visible plane.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtlasSampleSource {
    /// Index in the picture slice passed to [`AtlasCompositor::compose_with_sources`].
    pub picture_index: usize,
    /// Index in the layout's segment list.
    pub segment_index: usize,
    /// Horizontal sample index in the selected input plane.
    pub x: u32,
    /// Vertical sample index in the selected input plane.
    pub y: u32,
}

struct Placement {
    segment: AtlasMultistreamSegment,
    picture_index: usize,
    sizes: [[u32; 2]; 3],
}

/// Geometry for one rendered canvas. Stores at most 31 placements and no picture data.
pub struct AtlasSourceMap {
    geometry: Geometry,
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
        let AtlasModeInfo::Multistream(info) = &layout.atlas.mode_info else {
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
                placements,
            },
        ))
    }
}

impl AtlasSourceMap {
    /// Returns the last segment painted at this plane coordinate, or `None` for background.
    /// Clipped segments keep the scale of the full rectangle.
    ///
    /// # Errors
    /// Returns an error for coordinates outside the selected canvas plane.
    pub fn source(&self, plane: PlaneId, x: u32, y: u32) -> Result<Option<AtlasSampleSource>> {
        let [width, height] = self.geometry.plane_size(plane);
        if x >= width || y >= height {
            return Err(E::SampleOutOfBounds);
        }
        for (segment_index, placement) in self.placements.iter().enumerate().rev() {
            let seg = &placement.segment;
            let ext = self.geometry.plane_extent(seg, plane);
            let Some(dx) = x.checked_sub(seg.top_left_pos_x >> ext.sx) else {
                continue;
            };
            let Some(dy) = y.checked_sub(seg.top_left_pos_y >> ext.sy) else {
                continue;
            };
            if dx < ext.vis_w && dy < ext.vis_h {
                let [w, h] = placement.sizes[plane.index()];
                return Ok(Some(AtlasSampleSource {
                    picture_index: placement.picture_index,
                    segment_index,
                    x: (u64::from(dx) * u64::from(w) / u64::from(ext.full_w)) as u32,
                    y: (u64::from(dy) * u64::from(h) / u64::from(ext.full_h)) as u32,
                }));
            }
        }
        Ok(None)
    }
}
