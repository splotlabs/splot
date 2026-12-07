// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable owned decoded output plane storage.

use core::mem;

use crate::{PlaneBuf, PlaneRect, PlaneRefRows, PlaneSize, PlaneSlice, ReconError, ReconSample, Result};

/// Immutable owned decoded plane with explicit storage and visible geometry.
#[derive(Debug, Eq, PartialEq)]
pub struct Plane<T: ReconSample> {
    storage_size: PlaneSize,
    stride_samples: usize,
    visible_rect: PlaneRect,
    samples: PlaneBuf<T>,
}

impl<T: ReconSample> Plane<T> {
    /// A plane that holds no samples and allocates nothing.
    pub(crate) fn vacant() -> Self {
        Self {
            storage_size: PlaneSize::EMPTY,
            stride_samples: 0,
            visible_rect: PlaneRect::EMPTY,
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

    /// Checks [`Self::from_buf`] preconditions on a buffer of `len` samples.
    pub(crate) fn check_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        len: usize,
    ) -> Result<()> {
        if stride_samples < storage_size.width() {
            return Err(ReconError::StrideTooSmall {
                stride_samples,
                storage_width: storage_size.width(),
            });
        }
        visible_rect.ensure_within(storage_size)?;
        let required_samples = stride_samples.checked_mul(storage_size.height()).ok_or(
            ReconError::ArithmeticOverflow {
                context: "plane required sample count",
            },
        )?;
        if len != required_samples {
            return Err(ReconError::BufferLengthMismatch {
                expected: required_samples,
                actual: len,
            });
        }
        required_samples.checked_mul(mem::size_of::<T>()).ok_or(
            ReconError::ArithmeticOverflow {
                context: "plane allocation byte count",
            },
        )?;
        Ok(())
    }

    /// [`Self::from_buf`] after [`Self::check_buf`] accepted these parts.
    pub(crate) const fn from_checked_buf(
        storage_size: PlaneSize,
        stride_samples: usize,
        visible_rect: PlaneRect,
        samples: PlaneBuf<T>,
    ) -> Self {
        Self {
            storage_size,
            stride_samples,
            visible_rect,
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

    /// Returns the complete backing sample buffer starting at coded `(0, 0)`.
    pub fn samples(&self) -> &[T] {
        &self.samples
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
        PlaneSlice::from_parts(
            &self.samples,
            self.stride_samples,
            self.storage_size,
            self.visible_rect,
        )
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
        assert_eq!((plane.required_samples(), plane.allocation_bytes()), (12, 12));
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
