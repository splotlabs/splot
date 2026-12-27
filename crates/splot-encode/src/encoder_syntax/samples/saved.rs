// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reconstructed samples that a snapshot or a superblock edge keeps.

use splot_recon::{CurrentFrameSurface, PlaneId, PlaneRect, ReconSample};

use super::{EncoderSyntaxError, LumaRect, Result, Samples, TileSamples, rule};
use crate::frame::{ByDepth, by_depth};

/// The samples of one rectangle of each plane, in plane order.
#[derive(Default, PartialEq)]
pub(crate) struct SavedSamples<T> {
    rects: Vec<(PlaneId, PlaneRect)>,
    data: Vec<T>,
}

/// The [`SavedSamples`] of a tile in the sample type of the video.
pub(crate) type Saved = ByDepth<SavedSamples<u8>, SavedSamples<u16>>;

impl Saved {
    /// Zeroes the samples of each 4x4 cell for which `keep`, called with the
    /// plane, the column and the row of the cell, is false.
    #[cfg(debug_assertions)]
    pub(in crate::encoder_syntax) fn keep_cells(
        &mut self,
        keep: impl Fn(usize, usize, usize) -> bool,
    ) {
        by_depth!(self, saved => {
            let mut data = saved.data.iter_mut();
            for (plane, rect) in &saved.rects {
                for at in 0..rect.width() * rect.height() {
                    let (x, y) = (rect.x() + at % rect.width(), rect.y() + at / rect.width());
                    if let Some(sample) = data.next()
                        && !keep(plane.index(), x / 4, y / 4)
                    {
                        *sample = Default::default();
                    }
                }
            }
        });
    }
}

impl Samples {
    /// The samples of the luma rectangle `(x, y, w, h)`, clipped to storage, in
    /// the planes that `kept` names and the memory of `reused`. In a subsampled
    /// axis the chroma rectangle starts at the 8-sample luma origin, which a
    /// has-chroma leaf at an odd 4x4 position codes.
    pub(in crate::encoder_syntax) fn save(
        &self,
        rect: LumaRect,
        kept: [bool; 3],
        reused: Option<Saved>,
    ) -> Result<Saved> {
        Ok(match self {
            Self::Eight(tile) => Saved::Eight(tile.save(
                rect,
                kept,
                reused.and_then(Saved::eight).unwrap_or_default(),
            )?),
            Self::Ten(tile) => Saved::Ten(tile.save(
                rect,
                kept,
                reused.and_then(Saved::ten).unwrap_or_default(),
            )?),
        })
    }

    /// Copies the luma rectangle `area` of each plane from `from`, a
    /// reconstruction of the same frame.
    pub(in crate::encoder_syntax) fn copy_area(
        &mut self,
        from: &Self,
        area: LumaRect,
    ) -> Result<()> {
        let pair = self.as_mut().zip(from.as_ref());
        by_depth!(pair.map_err(rule("copied samples"))?, (tile, from) => tile.copy_area(from, area))
    }

    /// Puts what [`Self::save`] read back.
    pub(in crate::encoder_syntax) fn restore(&mut self, saved: &Saved) -> Result<()> {
        let pair = self.as_mut().zip(saved.as_ref());
        by_depth!(pair.map_err(rule("saved samples"))?, (tile, saved) => tile.restore(saved))
    }
}

impl<T: ReconSample> TileSamples<T> {
    /// The planes that `kept` names, each with its part of the luma rectangle,
    /// clipped to storage.
    fn plane_rects(
        &self,
        (x, y, w, h): LumaRect,
        kept: [bool; 3],
    ) -> Result<impl Iterator<Item = (PlaneId, PlaneRect)> + use<T>> {
        let format = self.info().pixel_format();
        let chroma = [format.subsampling_x(), format.subsampling_y()].map(usize::from);
        let planes = [
            (PlaneId::Y, [0, 0], kept[0]),
            (PlaneId::U, chroma, kept[1]),
            (PlaneId::V, chroma, kept[2]),
        ];
        let mut rects = [None; 3];
        let count = if format.is_monochrome() { 1 } else { 3 };
        for (rect, (id, [sx, sy], kept)) in rects.iter_mut().zip(&planes[..count]) {
            if !kept {
                continue;
            }
            let plane = self.workspace.plane(*id).map_err(rule("snapshot plane"))?;
            let size = plane.storage_size();
            let (px, py) = ((x & !(4 * sx)) >> sx, (y & !(4 * sy)) >> sy);
            let right = (x + w).div_ceil(1 << sx).min(size.width());
            let bottom = (y + h).div_ceil(1 << sy).min(size.height());
            let (pw, ph) = (right.saturating_sub(px), bottom.saturating_sub(py));
            if pw != 0 && ph != 0 {
                let area = PlaneRect::new(px, py, pw, ph).map_err(rule("snapshot rect"))?;
                *rect = Some((*id, area));
            }
        }
        Ok(rects.into_iter().flatten())
    }

    fn save(
        &self,
        area: LumaRect,
        kept: [bool; 3],
        mut saved: SavedSamples<T>,
    ) -> Result<SavedSamples<T>> {
        saved.rects.clear();
        saved.data.clear();
        for (id, rect) in self.plane_rects(area, kept)? {
            let rows = self.workspace.rect_rows(id, rect);
            saved.data.reserve(rect.width() * rect.height());
            for row in rows.map_err(rule("snapshot rows"))? {
                saved.data.extend_from_slice(row);
            }
            saved.rects.push((id, rect));
        }
        Ok(saved)
    }

    /// Copies the luma rectangle `area` of each plane from `from`, a
    /// reconstruction of the same frame.
    fn copy_area(&mut self, from: &Self, area: LumaRect) -> Result<()> {
        for (id, rect) in from.plane_rects(area, [true; 3])? {
            let rows = from.workspace.rect_rows(id, rect);
            let mut surface = CurrentFrameSurface::Frame(&mut self.workspace);
            let (to, stride) = surface.rect_mut(id, rect).ok_or(SHORT)?;
            for (to, from) in to
                .chunks_mut(stride)
                .zip(rows.map_err(rule("copied rows"))?)
            {
                to.get_mut(..from.len()).ok_or(SHORT)?.copy_from_slice(from);
            }
        }
        Ok(())
    }

    fn restore(&mut self, saved: &SavedSamples<T>) -> Result<()> {
        let mut data = &saved.data[..];
        for &(plane, rect) in &saved.rects {
            let len = rect.width() * rect.height();
            let (samples, rest) = data.split_at_checked(len).ok_or(SHORT)?;
            data = rest;
            self.workspace
                .write_rect_with(self.backend, plane, rect, samples, rect.width())
                .map_err(rule("restore rows"))?;
        }
        Ok(())
    }
}

const SHORT: EncoderSyntaxError =
    EncoderSyntaxError::Samples("fewer saved samples than their rectangles hold");
