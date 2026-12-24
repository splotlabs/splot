// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable owned decoded output plane storage.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::error::{len_err, ovf};
use crate::{
    PlaneBuf, PlanePool, PlaneRect, PlaneRefRows, PlaneSize, PlaneSlice, ReconSample, Result,
};
use core::mem;
use std::sync::Arc;

/// Padded sample border allocated on all four sides of full decoded/reference planes.
pub const PLANE_BORDER: usize = 16;

/// Immutable owned decoded plane with explicit storage and visible geometry.
#[derive(Debug)]
pub struct Plane<T: ReconSample> {
    storage_size: PlaneSize,
    stride_samples: usize,
    visible_rect: PlaneRect,
    coded_origin: usize,
    coded_end: usize,
    border: u16,
    samples: PlaneBuf<T>,
    /// Takes `samples` when this plane drops.
    pub(crate) pool: Option<Arc<PlanePool>>,
}
impl<T: ReconSample> Drop for Plane<T> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(mem::take(&mut self.samples));
        }
    }
}
impl<T: ReconSample + PartialEq> PartialEq for Plane<T> {
    fn eq(&self, other: &Self) -> bool {
        let sizes = |p: &Self| (p.storage_size, p.visible_rect, p.stride_samples);
        let place = |p: &Self| (p.coded_origin, p.coded_end, p.border);
        (sizes(self), place(self), &self.samples) == (sizes(other), place(other), &other.samples)
    }
}
impl<T: ReconSample + Eq> Eq for Plane<T> {}
impl<T: ReconSample> Plane<T> {
    pub(crate) fn vacant() -> Self {
        Self::from_padded_checked_buf(
            PlaneSize::EMPTY,
            0,
            PlaneRect::EMPTY,
            0,
            0,
            crate::plane_buf(),
        )
    }
    pub(crate) fn padded_layout(st: PlaneSize, border: usize) -> Result<(usize, usize, usize)> {
        let min_st = st
            .width()
            .checked_add(2 * border)
            .ok_or(ovf("padded plane width"))?;
        let stride =
            crate::plane_buf::plane_stride::<T>(min_st).ok_or(ovf("padded plane stride"))?;
        let (req, origin) = Self::padded_geometry(st, stride, border)?;
        Ok((stride, req, origin))
    }
    fn padded_geometry(st: PlaneSize, stride: usize, border: usize) -> Result<(usize, usize)> {
        let rows = st
            .height()
            .checked_add(2 * border)
            .ok_or(ovf("plane padded height"))?;
        let lead = border.wrapping_neg() % (crate::PLANE_ALIGNMENT / mem::size_of::<T>());
        let req = stride
            .checked_mul(rows)
            .and_then(|t| t.checked_add(lead))
            .ok_or(ovf("plane required sample count"))?;
        req.checked_mul(mem::size_of::<T>())
            .ok_or(ovf("plane allocation byte count"))?;
        let origin = border
            .checked_mul(stride)
            .and_then(|t| t.checked_add(lead + border))
            .ok_or(ovf("plane coded origin"))?;
        Ok((req, origin))
    }
    pub(crate) fn check_padded_buf(
        st: PlaneSize,
        stride: usize,
        vis: PlaneRect,
        origin: usize,
        border: u16,
        len: usize,
    ) -> Result<()> {
        let b = usize::from(border);
        if stride
            < st.width()
                .checked_add(2 * b)
                .ok_or(ovf("plane minimum stride"))?
        {
            return Err(crate::error::stride_err(stride, st.width()));
        }
        vis.ensure_within(st)?;
        let (req, exp_origin) = Self::padded_geometry(st, stride, b)?;
        if len != req || origin != exp_origin {
            return Err(len_err(req, len));
        }
        Ok(())
    }
    pub(crate) const fn from_padded_checked_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        coded_origin: usize,
        border: u16,
        samples: PlaneBuf<T>,
    ) -> Self {
        let coded_end = coded_origin + storage_size.height() * stride_samples;
        Self {
            storage_size,
            stride_samples,
            visible_rect,
            coded_origin,
            coded_end,
            border,
            samples,
            pool: None,
        }
    }
    crate::pub_getters! {
        "Creates a plane from owned sample storage."
        #[allow(clippy::needless_pass_by_value, reason = "callers give up the samples")] fn from_vec(st: PlaneSize, stride: usize, vis: PlaneRect, samples: Vec<T>) -> Result<Self> => Self::from_buf(st, stride, vis, crate::plane_buf::plane_buf_from(&samples));
        "`Self::from_vec` over aligned plane storage, without a copy."
        fn from_buf(st: PlaneSize, stride: usize, vis: PlaneRect, samples: PlaneBuf<T>) -> Result<Self> => { Self::check_padded_buf(st, stride, vis, 0, 0, samples.len())?; Ok(Self::from_padded_checked_buf(st, stride, vis, 0, 0, samples)) };
        "Returns the full storage dimensions in samples." const fn storage_size(&self) -> PlaneSize => self.storage_size;
        "Returns the storage stride in samples." const fn stride_samples(&self) -> usize => self.stride_samples;
        "Returns the visible decoded-output rectangle." const fn visible_rect(&self) -> PlaneRect => self.visible_rect;
        "Returns the visible decoded-output size." const fn visible_size(&self) -> PlaneSize => self.visible_rect.size();
        "Returns the required backing sample count." const fn required_samples(&self) -> usize => self.samples.len();
        "Returns the backing allocation size in bytes for the sample type." const fn allocation_bytes(&self) -> usize => self.samples.len() * mem::size_of::<T>();
        "Returns the complete sample buffer starting at coded `(0, 0)`." fn samples(&self) -> &[T] => &self.samples[self.coded_origin..self.coded_end];
        "Consumes the plane and returns the complete backing sample buffer." fn into_samples(mut self) -> PlaneBuf<T> => mem::take(&mut self.samples);
        "Iterates over visible decoded-output rows, excluding padding and stride." fn visible_rows(&self) -> PlaneRefRows<'_, T> => self.as_plane_ref().visible_rows();
        "Borrows this plane's storage as an immutable `PlaneSlice` without copying."
        fn as_plane_ref(&self) -> PlaneSlice<'_, T> => PlaneSlice::from_settled_parts(&self.samples[self.coded_origin..self.coded_end], &self.samples, self.coded_origin, self.stride_samples, self.storage_size, self.visible_rect, self.border);
    }
}

/// Extends padded borders for coded rows `start_row..end_row` within a contiguous backing slice.
pub fn extend_plane_borders_slice<T: ReconSample>(
    backing: &mut [T],
    first_row: usize,
    stride: usize,
    wid: usize,
    hgt: usize,
    start_row: usize,
    end_row: usize,
) {
    let right_start = PLANE_BORDER + wid;
    if wid == 0 || start_row >= end_row || end_row > hgt || right_start + PLANE_BORDER > stride {
        return;
    }
    let Some(off) = (PLANE_BORDER + start_row)
        .checked_sub(first_row)
        .and_then(|r| r.checked_mul(stride))
    else {
        return;
    };
    let Some(coded) = backing.get_mut(off..off + (end_row - start_row) * stride) else {
        return;
    };
    for row in coded.chunks_exact_mut(stride) {
        let (left, right) = (row[PLANE_BORDER], row[right_start - 1]);
        row[..PLANE_BORDER].fill(left);
        let (near, far) = row[right_start..].split_at_mut(PLANE_BORDER);
        near.fill(right);
        if !far.is_empty() {
            far.fill(right);
        }
    }
    if start_row == 0 && first_row == 0 {
        replicate_border_rows(backing, PLANE_BORDER * stride, 0, PLANE_BORDER, stride);
    }
    if end_row == hgt
        && let Some(src_row) = (PLANE_BORDER + hgt - 1).checked_sub(first_row)
    {
        let (src, dst0) = (src_row * stride, (src_row + 1) * stride);
        replicate_border_rows(backing, src, dst0, PLANE_BORDER, stride);
    }
}

fn replicate_border_rows<T: Copy>(
    backing: &mut [T],
    src: usize,
    dst0: usize,
    rows: usize,
    stride: usize,
) {
    let end = backing.len().min(dst0 + rows * stride);
    for dst_end in (dst0 + stride..=end).step_by(stride) {
        // splot-copy-ok: replicate the coded edge row into the padded border
        backing.copy_within(src..src + stride, dst_end - stride);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    #[test]
    fn plane_validates_geometry_and_iterates_visible_rows() {
        let (sz, vis) = (
            PlaneSize::new(4, 3).unwrap(),
            PlaneRect::new(1, 1, 2, 2).unwrap(),
        );
        assert!(matches!(
            Plane::from_vec(sz, 3, vis, vec![0_u8; 9]),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            Plane::from_vec(sz, 4, vis, vec![0_u8; 7]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            Plane::<u8>::from_vec(sz, usize::MAX, vis, Vec::new()),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
        assert!(matches!(
            Plane::from_vec(sz, 4, PlaneRect::new(3, 0, 2, 1).unwrap(), vec![0_u8; 12]),
            Err(ReconError::VisibleRectOutOfBounds { .. })
        ));
        let plane = Plane::from_vec(
            sz,
            4,
            vis,
            vec![0_u8, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23],
        )
        .unwrap();
        assert_eq!(
            (plane.required_samples(), plane.allocation_bytes()),
            (12, 12)
        );
        assert_eq!(
            plane.visible_rows().collect::<Vec<_>>(),
            vec![&[11, 12][..], &[21, 22][..]]
        );
        let p16 = Plane::from_vec(
            PlaneSize::new(2, 2).unwrap(),
            2,
            PlaneRect::new(0, 0, 2, 2).unwrap(),
            vec![0_u16; 4],
        )
        .unwrap();
        assert_eq!((p16.required_samples(), p16.allocation_bytes()), (4, 8));
    }
}
