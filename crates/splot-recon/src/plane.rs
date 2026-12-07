// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable owned decoded output plane storage.

use core::mem;

use crate::{
    PlaneBuf, PlaneRect, PlaneRefRows, PlaneSize, PlaneSlice, ReconError, ReconSample, Result,
};

/// Padded sample border allocated on all four sides of full decoded/reference planes.
///
/// 64 samples equals 64 bytes for `u8` and 128 bytes for `u16`, preserving the
/// 64-byte alignment of coded `(0, 0)` when row stride is a 64-byte multiple.
pub const PLANE_BORDER: usize = 64;

/// Immutable owned decoded plane with explicit storage and visible geometry.
#[derive(Debug, Eq, PartialEq)]
pub struct Plane<T: ReconSample> {
    storage_size: PlaneSize,
    stride_samples: usize,
    visible_rect: PlaneRect,
    coded_origin: usize,
    coded_end: usize,
    border: u16,
    samples: PlaneBuf<T>,
}

impl<T: ReconSample> Plane<T> {
    /// A plane that holds no samples and allocates nothing.
    pub(crate) fn vacant() -> Self {
        Self {
            storage_size: PlaneSize::EMPTY,
            stride_samples: 0,
            visible_rect: PlaneRect::EMPTY,
            coded_origin: 0,
            coded_end: 0,
            border: 0,
            samples: crate::plane_buf(),
        }
    }

    /// Creates a plane from owned sample storage.
    ///
    /// # Errors
    /// Returns [`ReconError`] if stride is too small, arithmetic overflows, `samples.len()` does
    /// not match the derived backing length, or `visible_rect` falls outside `storage_size`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers hand over plain Vec storage; it is copied into aligned storage"
    )]
    pub fn from_vec(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        samples: Vec<T>,
    ) -> Result<Self> {
        Self::from_buf(
            storage_size,
            stride_samples,
            visible_rect,
            crate::plane_buf::plane_buf_from(&samples),
        )
    }

    /// [`Self::from_vec`] over aligned plane storage, without a copy.
    ///
    /// # Errors
    /// See [`Self::from_vec`].
    pub fn from_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        samples: PlaneBuf<T>,
    ) -> Result<Self> {
        Self::check_buf(storage_size, stride_samples, visible_rect, samples.len())?;
        Ok(Self::from_checked_buf(
            storage_size,
            stride_samples,
            visible_rect,
            samples,
        ))
    }

    /// Computes `(stride_samples, required_samples, coded_origin)` for a plane
    /// allocated with `border`-sample borders on all four sides (`0` or [`PLANE_BORDER`]).
    pub(crate) fn padded_layout(
        storage_size: PlaneSize,
        border: usize,
    ) -> Result<(usize, usize, usize)> {
        let min_stride =
            storage_size
                .width()
                .checked_add(2 * border)
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "padded plane width",
                })?;
        let stride_samples = crate::plane_buf::plane_stride::<T>(min_stride).ok_or(
            ReconError::ArithmeticOverflow {
                context: "padded plane stride",
            },
        )?;
        let (required_samples, coded_origin) =
            Self::padded_geometry(storage_size, stride_samples, border)?;
        Ok((stride_samples, required_samples, coded_origin))
    }

    fn padded_geometry(
        storage_size: PlaneSize,
        stride_samples: usize,
        border: usize,
    ) -> Result<(usize, usize)> {
        let total_rows = storage_size.height().checked_add(2 * border).ok_or(
            ReconError::ArithmeticOverflow {
                context: "plane padded height",
            },
        )?;
        let required_samples =
            stride_samples
                .checked_mul(total_rows)
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "plane required sample count",
                })?;
        required_samples.checked_mul(mem::size_of::<T>()).ok_or(
            ReconError::ArithmeticOverflow {
                context: "plane allocation byte count",
            },
        )?;
        let coded_origin = border
            .checked_mul(stride_samples)
            .and_then(|top| top.checked_add(border))
            .ok_or(ReconError::ArithmeticOverflow {
                context: "plane coded origin",
            })?;
        Ok((required_samples, coded_origin))
    }

    /// Checks [`Self::from_buf`] preconditions on a buffer of `len` samples.
    pub(crate) fn check_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        len: usize,
    ) -> Result<()> {
        Self::check_padded_buf(storage_size, stride_samples, visible_rect, 0, 0, len)
    }

    /// Checks unbordered or padded plane backing preconditions.
    pub(crate) fn check_padded_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        coded_origin: usize,
        border: u16,
        len: usize,
    ) -> Result<()> {
        let border = usize::from(border);
        let min_stride =
            storage_size
                .width()
                .checked_add(2 * border)
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "plane minimum stride",
                })?;
        if stride_samples < min_stride {
            return Err(ReconError::StrideTooSmall {
                stride_samples,
                storage_width: storage_size.width(),
            });
        }
        visible_rect.ensure_within(storage_size)?;
        let (required_samples, expected_origin) =
            Self::padded_geometry(storage_size, stride_samples, border)?;
        if len != required_samples || coded_origin != expected_origin {
            return Err(ReconError::BufferLengthMismatch {
                expected: required_samples,
                actual: len,
            });
        }
        Ok(())
    }

    /// [`Self::from_buf`] after [`Self::check_buf`] accepted these parts.
    pub(crate) const fn from_checked_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        samples: PlaneBuf<T>,
    ) -> Self {
        Self::from_padded_checked_buf(storage_size, stride_samples, visible_rect, 0, 0, samples)
    }

    /// Creates a plane after [`Self::check_padded_buf`] accepted these parts.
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
        }
    }

    /// Returns the full storage dimensions in samples.
    pub const fn storage_size(&self) -> PlaneSize {
        self.storage_size
    }

    /// Returns the storage stride in samples.
    pub const fn stride_samples(&self) -> usize {
        self.stride_samples
    }

    /// Returns the visible decoded-output rectangle.
    pub const fn visible_rect(&self) -> PlaneRect {
        self.visible_rect
    }

    /// Returns the visible decoded-output size.
    pub const fn visible_size(&self) -> PlaneSize {
        self.visible_rect.size()
    }

    /// Returns the required backing sample count.
    pub const fn required_samples(&self) -> usize {
        self.samples.len()
    }

    /// Returns the backing allocation size in bytes for the sample type.
    pub const fn allocation_bytes(&self) -> usize {
        self.samples.len() * mem::size_of::<T>()
    }

    /// Returns the complete sample buffer starting at coded `(0, 0)`.
    #[inline]
    pub fn samples(&self) -> &[T] {
        &self.samples[self.coded_origin..self.coded_end]
    }

    /// Consumes the plane and returns the complete backing sample buffer.
    pub fn into_samples(self) -> PlaneBuf<T> {
        self.samples
    }

    /// Iterates over visible decoded-output rows, excluding padding and stride.
    pub fn visible_rows(&self) -> PlaneRefRows<'_, T> {
        self.as_plane_ref().visible_rows()
    }

    /// Borrows this plane's storage as an immutable [`PlaneSlice`] without copying.
    #[inline]
    pub fn as_plane_ref(&self) -> PlaneSlice<'_, T> {
        PlaneSlice::from_settled_parts(
            &self.samples[self.coded_origin..self.coded_end],
            &self.samples,
            self.coded_origin,
            self.stride_samples,
            self.storage_size,
            self.visible_rect,
            self.border,
        )
    }
}

/// Extends padded borders for coded rows `start_row..end_row` within a contiguous backing
/// slice whose first row is backing row `first_backing_row`.
///
/// Left and right borders (plus trailing stride alignment) are replicated for every row in
/// `start_row..end_row`. When `start_row == 0`, the top `border` rows are replicated from
/// coded row `0`; when `end_row == height`, the bottom `border` rows are replicated from
/// coded row `height - 1`. Disjoint stripes own disjoint backing row ranges.
#[expect(clippy::too_many_arguments)]
pub fn extend_plane_borders_slice<T: ReconSample>(
    backing_slice: &mut [T],
    first_backing_row: usize,
    stride: usize,
    width: usize,
    height: usize,
    border: usize,
    start_row: usize,
    end_row: usize,
) {
    if border == 0 || width == 0 || height == 0 || start_row >= end_row || end_row > height {
        return;
    }
    let right_start = border + width;
    if right_start > stride {
        return;
    }
    let Some(off) = (border + start_row)
        .checked_sub(first_backing_row)
        .and_then(|r| r.checked_mul(stride))
    else {
        return;
    };
    let right_end = (right_start + border).min(stride);
    let row_count = end_row - start_row;
    let Some(coded_rows) = backing_slice.get_mut(off..off + row_count * stride) else {
        return;
    };
    if border == PLANE_BORDER && right_end - right_start == PLANE_BORDER {
        if let Some(bytes) = T::u8_slice_mut(coded_rows) {
            for row in bytes.chunks_exact_mut(stride) {
                let left = row[PLANE_BORDER];
                let right = row[right_start - 1];
                if let Some(dst) = row[..PLANE_BORDER].first_chunk_mut::<PLANE_BORDER>() {
                    *dst = [left; PLANE_BORDER];
                }
                if let Some(dst) = row[right_start..right_end].first_chunk_mut::<PLANE_BORDER>() {
                    *dst = [right; PLANE_BORDER];
                }
            }
        } else if let Some(words) = T::u16_slice_mut(coded_rows) {
            for row in words.chunks_exact_mut(stride) {
                let left = row[PLANE_BORDER];
                let right = row[right_start - 1];
                for chunk in row[..PLANE_BORDER].as_chunks_mut::<16>().0 {
                    *chunk = [left; 16];
                }
                for chunk in row[right_start..right_end].as_chunks_mut::<16>().0 {
                    *chunk = [right; 16];
                }
            }
        }
    } else {
        for row in coded_rows.chunks_exact_mut(stride) {
            let left = row[border];
            let right = row[right_start - 1];
            row[..border].fill(left);
            row[right_start..right_end].fill(right);
        }
    }
    if start_row == 0 && first_backing_row == 0 {
        replicate_border_rows(backing_slice, border * stride, 0, border, stride);
    }
    if end_row == height
        && let Some(src_row) = (border + height - 1).checked_sub(first_backing_row)
    {
        let src = src_row * stride;
        let dst0 = src + stride;
        let rows = border.min(backing_slice.len().saturating_sub(dst0) / stride);
        replicate_border_rows(backing_slice, src, dst0, rows, stride);
    }
}

fn replicate_border_rows<T: Copy>(
    backing: &mut [T],
    src: usize,
    dst0: usize,
    rows: usize,
    stride: usize,
) {
    if rows == 0 || src + stride > backing.len() || dst0 + rows * stride > backing.len() {
        return;
    }
    // splot-copy-ok: seed padded border row from coded edge row
    backing.copy_within(src..src + stride, dst0);
    let mut filled = 1;
    while filled < rows {
        let chunk = filled.min(rows - filled) * stride;
        // splot-copy-ok: doubling replication into 64-sample padded border
        backing.copy_within(dst0..dst0 + chunk, dst0 + filled * stride);
        filled += filled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_validates_geometry_and_iterates_visible_rows() {
        let s = PlaneSize::new(4, 3).unwrap();
        let v = PlaneRect::new(1, 1, 2, 2).unwrap();
        assert!(matches!(
            Plane::from_vec(s, 3, v, vec![0_u8; 9]),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            Plane::from_vec(s, 4, v, vec![0_u8; 7]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            Plane::<u8>::from_vec(s, usize::MAX, v, Vec::new()),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
        assert!(matches!(
            Plane::from_vec(s, 4, PlaneRect::new(3, 0, 2, 1).unwrap(), vec![0_u8; 12]),
            Err(ReconError::VisibleRectOutOfBounds { .. })
        ));
        let samples = vec![0_u8, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23];
        let plane = Plane::from_vec(s, 4, v, samples).unwrap();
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
