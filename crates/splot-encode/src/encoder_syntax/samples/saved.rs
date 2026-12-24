// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reconstructed samples that a snapshot or a superblock edge keeps.

use splot_recon::{PlaneId, PlaneRect, ReconSample};

use super::{CodedSample, EncoderSyntaxError, LumaRect, Result, TileSamples, rule};

/// The samples of one rectangle of each plane, in plane order.
#[derive(Default, PartialEq)]
pub(in crate::encoder_syntax) struct SavedSamples<T = CodedSample> {
    rects: Vec<(PlaneId, PlaneRect)>,
    data: Vec<T>,
}

impl<T> SavedSamples<T> {
    pub(in crate::encoder_syntax) fn clear(&mut self) {
        self.rects.clear();
        self.data.clear();
    }
}

impl<T: ReconSample> TileSamples<T> {
    /// Appends the samples of the luma rectangle `(x, y, w, h)`, clipped to
    /// storage, to `saved`. In a subsampled axis the chroma rectangle starts
    /// at the 8-sample luma origin, which a has-chroma leaf at an odd 4x4
    /// position codes.
    pub(in crate::encoder_syntax) fn save(
        &self,
        (x, y, w, h): LumaRect,
        saved: &mut SavedSamples<T>,
    ) -> Result<()> {
        let format = self.info().pixel_format();
        let chroma = [format.subsampling_x(), format.subsampling_y()].map(usize::from);
        let planes = [
            (PlaneId::Y, [0, 0]),
            (PlaneId::U, chroma),
            (PlaneId::V, chroma),
        ];
        let count = if format.is_monochrome() { 1 } else { 3 };
        for &(id, [sx, sy]) in &planes[..count] {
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
        Ok(())
    }

    /// Puts what [`Self::save`] appended back.
    pub(in crate::encoder_syntax) fn restore(&mut self, saved: &SavedSamples<T>) -> Result<()> {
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
