// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned rectangular current-frame reconstruction storage.

use core::fmt;

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct OwnedFramePlaneRect {
    pub(super) plane: PlaneId,
    pub(super) storage_size: PlaneSize,
    pub(super) rect: PlaneRect,
    start: usize,
    len: usize,
}

impl OwnedFramePlaneRect {
    fn new(plane: PlaneId, storage_size: PlaneSize, rect: PlaneRect, start: usize) -> Result<Self> {
        ensure_rect_in_storage(plane, storage_size, rect)?;
        let len =
            rect.width()
                .checked_mul(rect.height())
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "owned rectangle sample count",
                })?;
        Ok(Self {
            plane,
            storage_size,
            rect,
            start,
            len,
        })
    }

    const fn end(&self) -> usize {
        self.start.saturating_add(self.len)
    }

    fn ensure_rect(&self, rect: PlaneRect) -> Result<()> {
        ensure_surface_rect(self.plane, self.rect, rect)
    }
}

fn publish_plane_into<T: ReconSample>(
    region: OwnedFramePlaneRect,
    samples: &[T],
    target: &mut CurrentFramePlane<T>,
) -> Result<()> {
    if target.storage_size != region.storage_size {
        return Err(ReconError::WorkspaceRectOutOfBounds {
            plane: region.plane,
            storage: target.storage_size.into(),
            rect: region.rect.into(),
        });
    }
    target.ensure_rect(region.rect)?;
    let stride = region.rect.width();
    let first_row = target.band_row(region.rect.y(), region.rect.height())?;
    for row in 0..region.rect.height() {
        let source = row * stride;
        let target_start = (first_row + row) * target.stride_samples() + region.rect.x();
        let target_end = target_start + stride;
        copy_row_samples(
            &mut target.samples[target_start..target_end],
            &samples[source..source + stride],
        );
    }
    Ok(())
}

/// Caller-owned Y/U/V storage for one rectangular current-frame region.
pub struct OwnedFrameRect<T: ReconSample> {
    info: DecodedFrameInfo,
    kernels: crate::KernelSelection,
    samples: Vec<T>,
    y: OwnedFramePlaneRect,
    u: Option<OwnedFramePlaneRect>,
    v: Option<OwnedFramePlaneRect>,
}

impl<T: ReconSample + fmt::Debug> fmt::Debug for OwnedFrameRect<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedFrameRect")
            .field("info", &self.info)
            .field("kernels", &self.kernels)
            .field("samples", &&self.samples[..self.active_len()])
            .field("y", &self.y)
            .field("u", &self.u)
            .field("v", &self.v)
            .finish()
    }
}

impl<T: ReconSample + PartialEq> PartialEq for OwnedFrameRect<T> {
    fn eq(&self, other: &Self) -> bool {
        self.info == other.info
            && self.kernels == other.kernels
            && self.y == other.y
            && self.u == other.u
            && self.v == other.v
            && self.samples[..self.active_len()] == other.samples[..other.active_len()]
    }
}

impl<T: ReconSample + Eq> Eq for OwnedFrameRect<T> {}

impl<T: ReconSample> OwnedFrameRect<T> {
    fn regions(
        info: DecodedFrameInfo,
        luma_rect: PlaneRect,
    ) -> Result<(
        OwnedFramePlaneRect,
        Option<OwnedFramePlaneRect>,
        Option<OwnedFramePlaneRect>,
    )> {
        let luma = info.storage_luma_size();
        let y_size = PlaneSize::new(luma.width(), luma.height())?;
        let chroma_size = info.pixel_format().chroma_size(luma)?;
        let chroma_rect = match chroma_size {
            Some(size) => Some(super::subsampled_rect(
                luma_rect,
                info.pixel_format().subsampling_x(),
                info.pixel_format().subsampling_y(),
                size,
            )?),
            None => None,
        };
        let y = OwnedFramePlaneRect::new(PlaneId::Y, y_size, luma_rect, 0)?;
        let u = chroma_rect
            .zip(chroma_size)
            .map(|(rect, size)| OwnedFramePlaneRect::new(PlaneId::U, size, rect, y.end()))
            .transpose()?;
        let v = u
            .zip(chroma_rect)
            .zip(chroma_size)
            .map(|((u, rect), size)| OwnedFramePlaneRect::new(PlaneId::V, size, rect, u.end()))
            .transpose()?;
        Ok((y, u, v))
    }

    /// Allocates one tightly packed rectangular reconstruction target for a decode that selected `kernels`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rect: PlaneRect,
        fill: T,
    ) -> Result<Self> {
        let mut rect = Self {
            info,
            kernels,
            samples: Vec::new(),
            y: OwnedFramePlaneRect::new(PlaneId::Y, info.storage_luma_size(), luma_rect, 0)?,
            u: None,
            v: None,
        };
        rect.reshape(info, kernels, luma_rect)?;
        rect.fill(fill);
        Ok(rect)
    }

    /// Returns the decoded-frame metadata for this rectangle.
    pub const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    /// The kernels of the decode this rectangle reconstructs for.
    pub const fn kernels(&self) -> crate::KernelSelection {
        self.kernels
    }

    /// Points this rectangle's storage at another region of the same frame.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn retarget(&mut self, luma_rect: PlaneRect) -> Result<()> {
        let (y, u, v) = Self::regions(self.info, luma_rect)?;
        let total = v.or(u).map_or_else(|| y.end(), |last| last.end());
        if total != self.active_len() {
            return Err(ReconError::WorkspaceRectOutOfBounds {
                plane: PlaneId::Y,
                storage: y.storage_size.into(),
                rect: luma_rect.into(),
            });
        }
        self.y = y;
        self.u = u;
        self.v = v;
        Ok(())
    }

    #[inline]
    fn active_len(&self) -> usize {
        self.v
            .or(self.u)
            .map_or_else(|| self.y.end(), |last| last.end())
    }

    /// Lays this rectangle out over another one, keeping the sample storage.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn reshape(
        &mut self,
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rect: PlaneRect,
    ) -> Result<()> {
        let (y, u, v) = Self::regions(info, luma_rect)?;
        let total = v.or(u).map_or_else(|| y.end(), |last| last.end());
        let prev_len = self.samples.len();
        if prev_len < total {
            self.samples
                .try_reserve_exact(total - prev_len)
                .map_err(|_| ReconError::WorkspaceAllocationFailed {
                    plane: PlaneId::Y,
                    context: "owned rectangle samples",
                })?;
            self.samples.resize(total, T::default());
        }
        self.info = info;
        self.kernels = kernels;
        self.y = y;
        self.u = u;
        self.v = v;
        Ok(())
    }

    /// Returns the luma rectangle in global frame coordinates.
    pub const fn luma_rect(&self) -> PlaneRect {
        self.y.rect
    }

    /// Resets every active sample while retaining the rectangle's allocation.
    pub fn fill(&mut self, sample: T) {
        let active = self.active_len();
        self.samples[..active].fill(sample);
    }

    pub(super) fn plane_storage_size(&self, plane: PlaneId) -> Result<PlaneSize> {
        Ok(select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref())?.storage_size)
    }

    pub(super) fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        let region = *select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref())?;
        ensure_rect_in_storage(region.plane, region.storage_size, rect)?;
        region.ensure_rect(rect)?;
        let local = PlaneRect::new(
            rect.x() - region.rect.x(),
            rect.y() - region.rect.y(),
            rect.width(),
            rect.height(),
        )?;
        Ok(PlaneSlice::from_parts(
            &self.samples[region.start..region.end()],
            region.rect.width(),
            region.rect.size(),
            local,
        )
        .visible_rows())
    }

    pub(super) fn plane_region_mut(
        &mut self,
        plane: PlaneId,
    ) -> Result<(OwnedFramePlaneRect, &mut [T])> {
        let region = *select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref())?;
        Ok((region, &mut self.samples[region.start..region.end()]))
    }

    pub(super) fn chroma_rects_mut(&mut self, rect: PlaneRect) -> Option<[(&mut [T], usize); 2]> {
        let (u, v) = (self.u?, self.v?);
        if clamp_rect_to_storage(PlaneId::U, u.storage_size, rect).ok()? != rect {
            return None;
        }
        u.ensure_rect(rect).ok()?;
        let (head, tail) = self.samples.split_at_mut_checked(v.start)?;
        let (x, y, stride) = (rect.x() - u.rect.x(), rect.y() - u.rect.y(), u.rect.width());
        Some([
            contiguous_span(head.get_mut(u.start..u.end())?, stride, x, y, rect).ok()?,
            contiguous_span(tail.get_mut(..v.len)?, stride, x, y, rect).ok()?,
        ])
    }

    /// Publishes this completed rectangle into its matching frame workspace.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn publish_into(&self, workspace: &mut CurrentFrameWorkspace<T>) -> Result<()> {
        for (region, target) in [
            (Some(self.y), Some(&mut workspace.y)),
            (self.u, workspace.u.as_mut()),
            (self.v, workspace.v.as_mut()),
        ] {
            if let (Some(region), Some(target)) = (region, target) {
                publish_plane_into(region, &self.samples[region.start..region.end()], target)?;
            }
        }
        Ok(())
    }
}
