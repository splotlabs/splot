// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reconstructed samples that a snapshot or a superblock edge keeps.

use splot_recon::{PlaneId, PlaneRect, ReconSample};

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

impl Samples {
    /// A small inter leaf can mark a whole 4x4 chroma cell. Its luma cells
    /// identify the samples it predicted. Keep the margin outside the superblock.
    #[cfg(debug_assertions)]
    pub(in crate::encoder_syntax) fn save_coded(
        &self,
        area: LumaRect,
        state: &super::TileBlockDecodedState,
        [left4, top4]: [usize; 2],
    ) -> Result<Saved> {
        let mut copy = self.save(area, [true; 3], None)?;
        let format = self.info().pixel_format();
        let coded = |plane, row: usize, col: usize| state.raw_rows(plane)[row] >> col & 1 != 0;
        by_depth!(&mut copy, saved => {
            let mut data = saved.data.iter_mut();
            for &(plane, rect) in &saved.rects {
                let (sx, sy) = format.plane_subsampling(plane);
                let samples = data.by_ref().take(rect.width() * rect.height());
                for (at, sample) in samples.enumerate() {
                    let x = rect.x() + at % rect.width();
                    let y = rect.y() + at / rect.width();
                    let col = ((x << sx) / 4).wrapping_sub(left4);
                    let row = ((y << sy) / 4).wrapping_sub(top4);
                    if row >= state.sb_size4() || col >= state.sb_size4() {
                        continue;
                    }
                    if !coded(plane.index(), row >> sy, col >> sx)
                        || ((sx, sy) != (0, 0) && !coded(0, row, col))
                    {
                        *sample = 0;
                    }
                }
            }
        });
        Ok(copy)
    }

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
    /// reconstruction of the same frame, through the memory of `spare`.
    pub(in crate::encoder_syntax) fn copy_area(
        &mut self,
        from: &Self,
        area: LumaRect,
        spare: &mut Option<Saved>,
    ) -> Result<()> {
        let saved = from.save(area, [true; 3], spare.take())?;
        self.restore(&saved)?;
        *spare = Some(saved);
        Ok(())
    }

    /// Puts what [`Self::save`] read back.
    pub(in crate::encoder_syntax) fn restore(&mut self, saved: &Saved) -> Result<()> {
        let pair = self.as_mut().zip(saved.as_ref());
        by_depth!(pair.map_err(rule("saved samples"))?, (tile, saved) => tile.restore(saved))
    }
}

impl<T: ReconSample> TileSamples<T> {
    fn save(
        &self,
        (x, y, w, h): LumaRect,
        kept: [bool; 3],
        mut saved: SavedSamples<T>,
    ) -> Result<SavedSamples<T>> {
        saved.rects.clear();
        saved.data.clear();
        let format = self.info().pixel_format();
        let chroma = [format.subsampling_x(), format.subsampling_y()].map(usize::from);
        let planes = [
            (PlaneId::Y, [0, 0], kept[0]),
            (PlaneId::U, chroma, kept[1]),
            (PlaneId::V, chroma, kept[2]),
        ];
        let count = if format.is_monochrome() { 1 } else { 3 };
        for &(id, [sx, sy], kept) in &planes[..count] {
            if !kept {
                continue;
            }
            let plane = self.workspace.plane(id).map_err(rule("snapshot plane"))?;
            let size = plane.storage_size();
            let (px, py) = ((x & !(4 * sx)) >> sx, (y & !(4 * sy)) >> sy);
            let right = (x + w).div_ceil(1 << sx).min(size.width());
            let bottom = (y + h).div_ceil(1 << sy).min(size.height());
            let (pw, ph) = (right.saturating_sub(px), bottom.saturating_sub(py));
            if pw == 0 || ph == 0 {
                continue;
            }
            let rect = PlaneRect::new(px, py, pw, ph).map_err(rule("snapshot rect"))?;
            let rows = self.workspace.rect_rows(id, rect);
            saved.data.reserve(pw * ph);
            for row in rows.map_err(rule("snapshot rows"))? {
                saved.data.extend_from_slice(row);
            }
            saved.rects.push((id, rect));
        }
        Ok(saved)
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
