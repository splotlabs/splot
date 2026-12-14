// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned rectangular current-frame reconstruction storage.

use super::*;
use core::fmt;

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
        let len = rect
            .width()
            .checked_mul(rect.height())
            .ok_or(ovf("owned rectangle sample count"))?;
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
}

/// Caller-owned Y/U/V storage for one rectangular current-frame region.
pub struct OwnedFrameRect<T: ReconSample> {
    info: DecodedFrameInfo,
    kernels: KernelSelection,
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
    fn eq(&self, o: &Self) -> bool {
        self.info == o.info
            && self.kernels == o.kernels
            && self.y == o.y
            && self.u == o.u
            && self.samples[..self.active_len()] == o.samples[..o.active_len()]
    }
}
impl<T: ReconSample + Eq> Eq for OwnedFrameRect<T> {}

impl<T: ReconSample> OwnedFrameRect<T> {
    fn regions(
        info: DecodedFrameInfo,
        luma: PlaneRect,
    ) -> Result<(OwnedFramePlaneRect, Option<OwnedFramePlaneRect>)> {
        let chroma = chroma_region(info, luma)?;
        let y = OwnedFramePlaneRect::new(PlaneId::Y, info.storage_luma_size(), luma, 0)?;
        Ok((
            y,
            chroma
                .map(|(sz, rc)| OwnedFramePlaneRect::new(PlaneId::U, sz, rc, y.end()))
                .transpose()?,
        ))
    }
    fn v(&self) -> Option<OwnedFramePlaneRect> {
        self.u.map(|u| OwnedFramePlaneRect {
            plane: PlaneId::V,
            start: u.end(),
            ..u
        })
    }
    fn sample_count(y: OwnedFramePlaneRect, u: Option<OwnedFramePlaneRect>) -> usize {
        u.map_or(y.end(), |u| u.end().saturating_add(u.len))
    }
    #[inline]
    fn active_len(&self) -> usize {
        Self::sample_count(self.y, self.u)
    }
    fn grow(&mut self, total: usize, fill: T) -> Result<()> {
        if let Some(add) = total.checked_sub(self.samples.len()).filter(|&n| n > 0) {
            self.samples.try_reserve_exact(add).map_err(|_| {
                ReconError::WorkspaceAllocationFailed {
                    plane: PlaneId::Y,
                    context: "owned rectangle samples",
                }
            })?;
            self.samples.resize(total, fill);
        }
        Ok(())
    }
    crate::pub_getters! {
        "Allocates one tightly packed rectangular reconstruction target for a decode that selected `kernels`."
        fn new(info: DecodedFrameInfo, kernels: KernelSelection, luma: PlaneRect, fill: T) -> Result<Self> => { let (y, u) = Self::regions(info, luma)?; let mut r = Self { info, kernels, samples: Vec::new(), y, u }; r.grow(r.active_len(), fill)?; Ok(r) };
        "Returns the decoded-frame metadata for this rectangle." const fn info(&self) -> DecodedFrameInfo => self.info;
        "The kernels of the decode this rectangle reconstructs for." const fn kernels(&self) -> KernelSelection => self.kernels;
        "Returns the luma rectangle in global frame coordinates." const fn luma_rect(&self) -> PlaneRect => self.y.rect;
        "Reuses storage for a new rectangle; write or fill active samples before reading."
        fn reshape(&mut self, info: DecodedFrameInfo, kernels: KernelSelection, luma: PlaneRect) -> Result<()> => { let (y, u) = Self::regions(info, luma)?; self.grow(Self::sample_count(y, u), T::default())?; (self.info, self.kernels, self.y, self.u) = (info, kernels, y, u); Ok(()) };
        "Resets every active sample while retaining the rectangle's allocation."
        fn fill(&mut self, sample: T) => { let active = self.active_len(); self.samples[..active].fill(sample); };
        "Publishes this completed rectangle into its matching frame workspace."
        fn publish_into(&self, ws: &mut CurrentFrameWorkspace<T>) -> Result<()> => {
            for (reg, dst) in [(Some(self.y), Some(&mut ws.y)), (self.u, ws.u.as_mut()), (self.v(), ws.v.as_mut())] {
                if let (Some(reg), Some(dst)) = (reg, dst) {
                    if dst.storage_size != reg.storage_size { return Err(oob(reg.plane, dst.storage_size, reg.rect)); }
                    dst.ensure_rect(reg.rect)?;
                    let st = dst.stride_samples();
                    copy_disjoint_rect(&self.samples[reg.start..reg.end()], reg.rect.width(), &mut dst.samples[(reg.rect.y() - dst.origin_y) * st + reg.rect.x()..], st, reg.rect.width(), reg.rect.height());
                }
            }
            Ok(())
        };
    }
    pub(super) fn plane_storage_size(&self, plane: PlaneId) -> Result<PlaneSize> {
        Ok(select_plane(plane, self.y, self.u, self.v())?.storage_size)
    }
    pub(super) fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        let reg = select_plane(plane, self.y, self.u, self.v())?;
        ensure_rect_in_storage(reg.plane, reg.storage_size, rect)?;
        ensure_surface_rect(reg.rect, rect)?;
        slice_rect_rows(
            &self.samples[reg.start..reg.end()],
            reg.rect.width(),
            reg.rect.size(),
            (reg.rect.x(), reg.rect.y()),
            rect,
        )
    }
    pub(super) fn plane_region_mut(
        &mut self,
        plane: PlaneId,
    ) -> Result<(OwnedFramePlaneRect, &mut [T])> {
        let reg = select_plane(plane, self.y, self.u, self.v())?;
        Ok((reg, &mut self.samples[reg.start..reg.end()]))
    }
    pub(super) fn chroma_rects_mut(&mut self, rect: PlaneRect) -> Option<[(&mut [T], usize); 2]> {
        let u = self.u?;
        if clamp_rect_to_storage(PlaneId::U, u.storage_size, rect).ok()? != rect {
            return None;
        }
        ensure_surface_rect(u.rect, rect).ok()?;
        let (head, tail) = self.samples.split_at_mut_checked(u.end())?;
        let (lx, ly, st) = (rect.x() - u.rect.x(), rect.y() - u.rect.y(), u.rect.width());
        Some([
            contiguous_span(head.get_mut(u.start..u.end())?, st, lx, ly, rect).ok()?,
            contiguous_span(tail.get_mut(..u.len)?, st, lx, ly, rect).ok()?,
        ])
    }
}
