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
        ensure_surface_rect(self.rect, rect)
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
    let first_row = region.rect.y() - target.origin_y;
    let stride = target.stride_samples();
    let start = first_row * stride + region.rect.x();
    copy_disjoint_rect(
        samples,
        region.rect.width(),
        &mut target.samples[start..],
        stride,
        region.rect.width(),
        region.rect.height(),
    );
    Ok(())
}

/// Caller-owned Y/U/V storage for one rectangular current-frame region.
pub struct OwnedFrameRect<T: ReconSample> {
    info: DecodedFrameInfo,
    kernels: crate::KernelSelection,
    samples: Vec<T>,
    y: OwnedFramePlaneRect,
    u: Option<OwnedFramePlaneRect>,
}

impl<T: ReconSample + fmt::Debug> fmt::Debug for OwnedFrameRect<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedFrameRect")
            .field("info", &self.info)
            .field("kernels", &self.kernels)
            .field("samples", &&self.samples[..self.active_len()])
            .field("y", &self.y)
            .field("u", &self.u)
            .field("v", &self.v())
            .finish()
    }
}

impl<T: ReconSample + PartialEq> PartialEq for OwnedFrameRect<T> {
    fn eq(&self, other: &Self) -> bool {
        self.info == other.info
            && self.kernels == other.kernels
            && self.y == other.y
            && self.u == other.u
            && self.samples[..self.active_len()] == other.samples[..other.active_len()]
    }
}

impl<T: ReconSample + Eq> Eq for OwnedFrameRect<T> {}

impl<T: ReconSample> OwnedFrameRect<T> {
    fn regions(
        info: DecodedFrameInfo,
        luma_rect: PlaneRect,
    ) -> Result<(OwnedFramePlaneRect, Option<OwnedFramePlaneRect>)> {
        let chroma = chroma_region(info, luma_rect)?;
        let y = OwnedFramePlaneRect::new(PlaneId::Y, info.storage_luma_size(), luma_rect, 0)?;
        Ok((y, Self::chroma(y, chroma)?))
    }

    fn chroma(
        y: OwnedFramePlaneRect,
        chroma: Option<(PlaneSize, PlaneRect)>,
    ) -> Result<Option<OwnedFramePlaneRect>> {
        chroma
            .map(|(size, rect)| OwnedFramePlaneRect::new(PlaneId::U, size, rect, y.end()))
            .transpose()
    }

    fn v(&self) -> Option<OwnedFramePlaneRect> {
        self.u.map(|u| OwnedFramePlaneRect {
            plane: PlaneId::V,
            start: u.end(),
            ..u
        })
    }

    /// Allocates one tightly packed rectangular reconstruction target for a decode that selected `kernels`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn new(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rect: PlaneRect,
        fill: T,
    ) -> Result<Self> {
        let y = OwnedFramePlaneRect::new(PlaneId::Y, info.storage_luma_size(), luma_rect, 0)?;
        let mut rect = Self {
            info,
            kernels,
            samples: Vec::new(),
            y,
            u: Self::chroma(y, chroma_region(info, luma_rect)?)?,
        };
        rect.grow(rect.active_len(), fill)?;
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
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn retarget(&mut self, luma_rect: PlaneRect) -> Result<()> {
        let (y, u) = Self::regions(self.info, luma_rect)?;
        let total = Self::sample_count(y, u);
        if total != self.active_len() {
            return Err(ReconError::WorkspaceRectOutOfBounds {
                plane: PlaneId::Y,
                storage: y.storage_size.into(),
                rect: luma_rect.into(),
            });
        }
        (self.y, self.u) = (y, u);
        Ok(())
    }

    fn sample_count(y: OwnedFramePlaneRect, u: Option<OwnedFramePlaneRect>) -> usize {
        u.map_or_else(|| y.end(), |u| u.end().saturating_add(u.len))
    }

    #[inline]
    fn active_len(&self) -> usize {
        Self::sample_count(self.y, self.u)
    }

    /// Reuses storage for a new rectangle. Retained samples keep their previous values.
    /// Write or fill the active region before reading its samples.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn reshape(
        &mut self,
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rect: PlaneRect,
    ) -> Result<()> {
        let (y, u) = Self::regions(info, luma_rect)?;
        self.grow(Self::sample_count(y, u), T::default())?;
        self.info = info;
        self.kernels = kernels;
        (self.y, self.u) = (y, u);
        Ok(())
    }

    fn grow(&mut self, total: usize, fill: T) -> Result<()> {
        let prev_len = self.samples.len();
        if prev_len < total {
            self.samples
                .try_reserve_exact(total - prev_len)
                .map_err(|_| ReconError::WorkspaceAllocationFailed {
                    plane: PlaneId::Y,
                    context: "owned rectangle samples",
                })?;
            self.samples.resize(total, fill);
        }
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
        Ok(select_plane(plane, self.y, self.u, self.v())?.storage_size)
    }

    pub(super) fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        let region = select_plane(plane, self.y, self.u, self.v())?;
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
        let region = select_plane(plane, self.y, self.u, self.v())?;
        Ok((region, &mut self.samples[region.start..region.end()]))
    }

    pub(super) fn chroma_rects_mut(&mut self, rect: PlaneRect) -> Option<[(&mut [T], usize); 2]> {
        let u = self.u?;
        if clamp_rect_to_storage(PlaneId::U, u.storage_size, rect).ok()? != rect {
            return None;
        }
        u.ensure_rect(rect).ok()?;
        let (head, tail) = self.samples.split_at_mut_checked(u.end())?;
        let (x, y, stride) = (rect.x() - u.rect.x(), rect.y() - u.rect.y(), u.rect.width());
        Some([
            contiguous_span(head.get_mut(u.start..u.end())?, stride, x, y, rect).ok()?,
            contiguous_span(tail.get_mut(..u.len)?, stride, x, y, rect).ok()?,
        ])
    }

    /// Publishes this completed rectangle into its matching frame workspace.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn publish_into(&self, workspace: &mut CurrentFrameWorkspace<T>) -> Result<()> {
        for (region, target) in [
            (Some(self.y), Some(&mut workspace.y)),
            (self.u, workspace.u.as_mut()),
            (self.v(), workspace.v.as_mut()),
        ] {
            if let (Some(region), Some(target)) = (region, target) {
                publish_plane_into(region, &self.samples[region.start..region.end()], target)?;
            }
        }
        Ok(())
    }
}
