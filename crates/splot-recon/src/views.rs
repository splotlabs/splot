// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical borrowed plane and frame views (`PlaneSlice`, `PlaneMut`, `FrameRef`).

use crate::{
    BitDepth, DecodedFrameInfo, Plane, PlaneId, PlaneRect, PlaneSize, ReconError, ReconSample,
    Result,
};
use splot_core::simd::SimdBackend;

fn validate_plane_view(
    samples_len: usize,
    stride_samples: usize,
    visible_rect: PlaneRect,
) -> Result<PlaneSize> {
    let row_end = visible_rect.x().checked_add(visible_rect.width()).ok_or(
        ReconError::ArithmeticOverflow {
            context: "plane view visible row end",
        },
    )?;
    if stride_samples < row_end {
        return Err(ReconError::StrideTooSmall {
            stride_samples,
            storage_width: row_end,
        });
    }
    let bottom = visible_rect.y().checked_add(visible_rect.height()).ok_or(
        ReconError::ArithmeticOverflow {
            context: "plane view bottom row",
        },
    )?;
    let required = (bottom - 1)
        .checked_mul(stride_samples)
        .and_then(|last| last.checked_add(row_end))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "plane view required length",
        })?;
    if required > samples_len {
        return Err(ReconError::BufferLengthMismatch {
            expected: required,
            actual: samples_len,
        });
    }
    PlaneSize::new(row_end, bottom)
}

const ORIGIN_MASK: u32 = 0x00ff_ffff;

#[inline]
const fn pack_origin_border(coded_origin: usize, border: u16) -> u32 {
    if coded_origin <= ORIGIN_MASK as usize {
        let b = if border > u8::MAX as u16 {
            u8::MAX as u32
        } else {
            border as u32
        };
        (b << 24) | (coded_origin as u32)
    } else {
        0
    }
}

/// Canonical immutable view over a decoded or reference plane, with optional padded borders and progressive readable-row prefix.
#[derive(Clone, Copy, Debug)]
pub struct PlaneSlice<'a, T: ReconSample = u16> {
    samples: &'a [T],
    backing: &'a [T],
    origin_and_border: u32,
    stride_samples: u32,
    width: u32,
    height: u32,
    readable_rows: u32,
    visible_x: u32,
    visible_y: u32,
    visible_width: u32,
    visible_height: u32,
}

/// Backward-compatible alias for `PlaneSlice`.
pub type PlaneRef<'a, T> = PlaneSlice<'a, T>;

impl<'a, T: ReconSample> PlaneSlice<'a, T> {
    /// Borrows `samples` as an immutable plane view over `visible_rect`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(samples: &'a [T], stride_samples: usize, visible_rect: PlaneRect) -> Result<Self> {
        let storage_size = validate_plane_view(samples.len(), stride_samples, visible_rect)?;
        Ok(Self::from_parts(
            samples,
            stride_samples,
            storage_size,
            visible_rect,
        ))
    }

    /// Borrows a contiguous row-major `width * height` sample buffer.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn from_contiguous(samples: &'a [T], width: usize, height: usize) -> Result<Self> {
        let expected = width
            .checked_mul(height)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "plane slice size",
            })?;
        if samples.len() != expected {
            return Err(ReconError::BufferLengthMismatch {
                expected,
                actual: samples.len(),
            });
        }
        Self::from_strided(samples, width, width, height)
    }

    /// Borrows `height` rows of `width` samples spaced `stride` samples apart.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn from_strided(
        samples: &'a [T],
        stride: usize,
        width: usize,
        height: usize,
    ) -> Result<Self> {
        Self::from_published_padded(samples, 0, stride, width, height, height, 0)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn from_published_strided(
        samples: &'a [T],
        stride: usize,
        width: usize,
        height: usize,
        readable_rows: usize,
    ) -> Result<Self> {
        Self::from_published_padded(samples, 0, stride, width, height, readable_rows, 0)
    }

    /// Borrows a full-geometry plane backed by an already-published padded buffer.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn from_published_padded(
        backing: &'a [T],
        coded_origin: usize,
        stride: usize,
        width: usize,
        height: usize,
        readable_rows: usize,
        border: u16,
    ) -> Result<Self> {
        if width == 0 {
            return Err(ReconError::ZeroDimension {
                field: "plane slice width",
            });
        }
        if height == 0 {
            return Err(ReconError::ZeroDimension {
                field: "plane slice height",
            });
        }
        if readable_rows == 0 || readable_rows > height {
            return Err(ReconError::BufferLengthMismatch {
                expected: width,
                actual: 0,
            });
        }
        let samples = backing
            .get(coded_origin..)
            .ok_or(ReconError::BufferLengthMismatch {
                expected: coded_origin,
                actual: backing.len(),
            })?;
        let required = (readable_rows - 1)
            .checked_mul(stride)
            .and_then(|prefix| prefix.checked_add(width))
            .ok_or(ReconError::ArithmeticOverflow {
                context: "plane slice size",
            })?;
        if stride < width || samples.len() < required {
            return Err(ReconError::BufferLengthMismatch {
                expected: required,
                actual: samples.len(),
            });
        }
        Ok(Self::from_padded_parts(
            backing,
            coded_origin,
            stride,
            PlaneSize::new_unchecked(width, height),
            PlaneRect::new_unchecked(0, 0, width, height),
            crate::error::sat_u32(readable_rows),
            border,
        ))
    }

    /// Borrows every row of a settled `Plane`, or `None` for a vacant one.
    #[inline]
    pub fn of_plane(plane: &'a Plane<T>) -> Option<Self> {
        let size = plane.storage_size();
        (size.width() != 0 && size.height() != 0).then(|| plane.as_plane_ref())
    }

    #[inline]
    pub(crate) fn from_padded_parts(
        backing: &'a [T],
        coded_origin: usize,
        stride_samples: usize,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        readable_rows: u32,
        border: u16,
    ) -> Self {
        let samples = if coded_origin == 0 && border == 0 {
            backing
        } else {
            let end = coded_origin
                .saturating_add((readable_rows as usize).saturating_mul(stride_samples))
                .min(backing.len());
            backing.get(coded_origin..end).unwrap_or_default()
        };
        Self {
            samples,
            backing,
            origin_and_border: pack_origin_border(coded_origin, border),
            stride_samples: crate::error::sat_u32(stride_samples),
            width: crate::error::sat_u32(storage_size.width()),
            height: crate::error::sat_u32(storage_size.height()),
            readable_rows,
            visible_x: crate::error::sat_u32(visible_rect.x()),
            visible_y: crate::error::sat_u32(visible_rect.y()),
            visible_width: crate::error::sat_u32(visible_rect.width()),
            visible_height: crate::error::sat_u32(visible_rect.height()),
        }
    }

    #[inline]
    pub(crate) const fn from_settled_parts(
        samples: &'a [T],
        backing: &'a [T],
        coded_origin: usize,
        stride_samples: usize,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        border: u16,
    ) -> Self {
        let height = crate::error::sat_u32(storage_size.height());
        Self {
            samples,
            backing,
            origin_and_border: pack_origin_border(coded_origin, border),
            stride_samples: crate::error::sat_u32(stride_samples),
            width: crate::error::sat_u32(storage_size.width()),
            height,
            readable_rows: height,
            visible_x: crate::error::sat_u32(visible_rect.x()),
            visible_y: crate::error::sat_u32(visible_rect.y()),
            visible_width: crate::error::sat_u32(visible_rect.width()),
            visible_height: crate::error::sat_u32(visible_rect.height()),
        }
    }

    #[inline]
    pub(crate) const fn from_parts(
        samples: &'a [T],
        stride_samples: usize,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
    ) -> Self {
        Self::from_settled_parts(
            samples,
            samples,
            0,
            stride_samples,
            storage_size,
            visible_rect,
            0,
        )
    }

    /// Returns the storage stride in samples.
    #[inline]
    pub const fn stride_samples(&self) -> usize {
        self.stride_samples as usize
    }

    /// Returns the coded storage dimensions in samples.
    #[inline]
    pub const fn storage_size(&self) -> PlaneSize {
        PlaneSize::new_unchecked(self.width as usize, self.height as usize)
    }

    /// Returns the coded width in samples.
    #[inline]
    pub const fn width(&self) -> usize {
        self.width as usize
    }

    /// Returns the coded height in samples.
    #[inline]
    pub const fn height(&self) -> usize {
        self.height as usize
    }

    /// Returns the visible rectangle in coded coordinates.
    #[inline]
    pub const fn visible_rect(&self) -> PlaneRect {
        PlaneRect::new_unchecked(
            self.visible_x as usize,
            self.visible_y as usize,
            self.visible_width as usize,
            self.visible_height as usize,
        )
    }

    /// Returns the visible size.
    #[inline]
    pub const fn visible_size(&self) -> PlaneSize {
        PlaneSize::new_unchecked(self.visible_width as usize, self.visible_height as usize)
    }

    /// Returns the number of published readable rows.
    #[inline]
    pub const fn readable_rows(&self) -> usize {
        self.readable_rows as usize
    }

    /// Returns `(border_x, border_top, border_bottom)` in samples.
    #[inline]
    pub const fn borders(&self) -> (u16, u16, u16) {
        let b = (self.origin_and_border >> 24) as u16;
        (
            b,
            b,
            if self.readable_rows == self.height {
                b
            } else {
                0
            },
        )
    }

    /// Returns the sample offset of coded `(0, 0)` within the backing allocation.
    #[inline]
    pub const fn coded_origin(&self) -> usize {
        (self.origin_and_border & ORIGIN_MASK) as usize
    }

    /// Returns the sample buffer starting at coded `(0, 0)`, including row stride padding.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub const fn samples(&self) -> &'a [T] {
        self.samples
    }

    /// Iterates over visible rows, excluding stride padding.
    pub fn visible_rows(&self) -> PlaneRefRows<'a, T> {
        let rect = self.visible_rect();
        let height = self
            .readable_rows()
            .saturating_sub(rect.y())
            .min(rect.height());
        PlaneRefRows {
            samples: self.samples(),
            stride_samples: self.stride_samples(),
            visible_rect: PlaneRect::new_unchecked(rect.x(), rect.y(), rect.width(), height),
            next_row: 0,
        }
    }

    /// Reads `refrow`, clamping to readable rows and storage width.
    #[inline]
    pub fn sample(&self, row: usize, col: usize) -> i32 {
        let row = row.min(self.readable_rows().saturating_sub(1));
        let col = col.min(self.width().saturating_sub(1));
        i32::from(self.samples()[row * self.stride_samples() + col].to_u16())
    }

    /// Row `row` of the view (`width()` samples), clamped like `Self::sample`.
    #[inline]
    pub fn row(&self, row: usize) -> &'a [T] {
        let row = row.min(self.readable_rows().saturating_sub(1));
        let start = row * self.stride_samples();
        &self.samples()[start..start + self.width()]
    }

    /// Returns the `width()` samples of `row`, or `None` past the published prefix.
    #[must_use]
    #[inline]
    pub fn readable_row(&self, row: usize) -> Option<&'a [T]> {
        if row >= self.readable_rows() {
            return None;
        }
        self.samples()
            .get(row * self.stride_samples()..)?
            .get(..self.width())
    }

    /// Returns `len` samples from column `x` of each row in `rows`, or `None` if out of bounds.
    #[must_use]
    pub fn readable_spans<const N: usize>(
        &self,
        rows: [usize; N],
        x: usize,
        len: usize,
    ) -> Option<[&'a [T]; N]> {
        if x.checked_add(len)? > self.width() {
            return None;
        }
        let samples = self.samples();
        let stride = self.stride_samples();
        let mut spans = [&samples[..0]; N];
        for (span, row) in spans.iter_mut().zip(rows) {
            if row >= self.readable_rows() {
                return None;
            }
            let start = row * stride + x;
            *span = samples.get(start..start + len)?;
        }
        Some(spans)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(crate) fn geometry(&self) -> [usize; 4] {
        [
            self.stride_samples(),
            self.width(),
            self.readable_rows(),
            self.samples().len(),
        ]
    }

    #[inline]
    pub(crate) fn rows_from(&self, row: usize) -> Option<(&'a [T], usize)> {
        let stride = self.stride_samples();
        Some((self.samples().get(row * stride..)?, stride))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn direct_padded_border_window(
        &self,
        col: i32,
        row: i32,
        cols: usize,
        rows: usize,
        reach_cols: usize,
        [first_x, first_y, last_x, last_y]: [i32; 4],
    ) -> Option<(&'a [T], usize, usize)> {
        let b = (self.origin_and_border >> 24) as i32;
        let w = self.width as i32;
        let h = self.height as i32;
        let rh = self.readable_rows as i32;
        if b == 0
            || rows == 0
            || first_x > last_x
            || first_y > last_y
            || first_x >= w
            || last_x < 0
            || first_y >= rh
            || last_y < 0
        {
            return None;
        }
        let eff_min_x = if first_x <= 0 { -b } else { first_x };
        let eff_max_x = if last_x >= w - 1 { w + b } else { last_x + 1 };
        let eff_min_y = if first_y <= 0 { -b } else { first_y };
        let eff_max_y = if rh == h && last_y >= h - 1 {
            h + b
        } else {
            last_y.min(rh - 1) + 1
        };
        if col < eff_min_x
            || col + cols as i32 > eff_max_x
            || row < eff_min_y
            || row + rows as i32 > eff_max_y
        {
            return None;
        }
        let stride = self.stride_samples as usize;
        let coded_origin = (self.origin_and_border & ORIGIN_MASK) as isize;
        let origin = coded_origin
            .checked_add(row as isize * stride as isize)?
            .checked_add(col as isize)?;
        let origin = usize::try_from(origin).ok()?;
        let end = origin.checked_add((rows - 1) * stride + reach_cols)?;
        (end <= self.backing.len()).then_some((self.backing, stride, origin))
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn cast_samples<U: ReconSample>(
        &self,
        samples: Option<&'a [U]>,
        backing: Option<&'a [U]>,
    ) -> Option<PlaneSlice<'a, U>> {
        Some(PlaneSlice {
            samples: samples?,
            backing: backing?,
            origin_and_border: self.origin_and_border,
            stride_samples: self.stride_samples,
            width: self.width,
            height: self.height,
            readable_rows: self.readable_rows,
            visible_x: self.visible_x,
            visible_y: self.visible_y,
            visible_width: self.visible_width,
            visible_height: self.visible_height,
        })
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(crate) fn as_u8(&self) -> Option<PlaneSlice<'a, u8>> {
        self.cast_samples(T::u8_slice(self.samples), T::u8_slice(self.backing))
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(crate) fn as_u16(&self) -> Option<PlaneSlice<'a, u16>> {
        self.cast_samples(T::u16_slice(self.samples), T::u16_slice(self.backing))
    }
}

/// Iterator over visible rows of a `PlaneSlice`.
#[derive(Clone, Debug)]
pub struct PlaneRefRows<'a, T: ReconSample> {
    samples: &'a [T],
    stride_samples: usize,
    visible_rect: PlaneRect,
    next_row: usize,
}

impl<'a, T: ReconSample> Iterator for PlaneRefRows<'a, T> {
    type Item = &'a [T];

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_row >= self.visible_rect.height() {
            return None;
        }
        let row = self.visible_rect.y() + self.next_row;
        let start = row * self.stride_samples + self.visible_rect.x();
        let end = start + self.visible_rect.width();
        self.next_row += 1;
        Some(&self.samples[start..end])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.visible_rect.height() - self.next_row;
        (remaining, Some(remaining))
    }
}

impl<T: ReconSample> ExactSizeIterator for PlaneRefRows<'_, T> {}

/// Canonical exclusive mutable view over plane or block sample storage.
#[derive(Debug)]
pub struct PlaneMut<'a, T: ReconSample> {
    samples: &'a mut [T],
    stride_samples: u32,
    width: u32,
    height: u32,
    visible_x: u32,
    visible_y: u32,
    visible_width: u32,
    visible_height: u32,
}

impl<'a, T: ReconSample> PlaneMut<'a, T> {
    /// Borrows `samples` as an exclusive plane view.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(
        samples: &'a mut [T],
        stride_samples: usize,
        visible_rect: PlaneRect,
    ) -> Result<Self> {
        let storage_size = validate_plane_view(samples.len(), stride_samples, visible_rect)?;
        Ok(Self::from_parts(
            samples,
            stride_samples,
            storage_size,
            visible_rect,
        ))
    }

    #[inline]
    pub(crate) const fn from_parts(
        samples: &'a mut [T],
        stride_samples: usize,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
    ) -> Self {
        Self {
            samples,
            stride_samples: crate::error::sat_u32(stride_samples),
            width: crate::error::sat_u32(storage_size.width()),
            height: crate::error::sat_u32(storage_size.height()),
            visible_x: crate::error::sat_u32(visible_rect.x()),
            visible_y: crate::error::sat_u32(visible_rect.y()),
            visible_width: crate::error::sat_u32(visible_rect.width()),
            visible_height: crate::error::sat_u32(visible_rect.height()),
        }
    }

    /// Returns the storage stride in samples.
    #[inline]
    pub const fn stride_samples(&self) -> usize {
        self.stride_samples as usize
    }

    /// Returns the coded storage dimensions.
    #[inline]
    pub const fn storage_size(&self) -> PlaneSize {
        PlaneSize::new_unchecked(self.width as usize, self.height as usize)
    }

    /// Returns the visible or active block rectangle.
    #[inline]
    pub const fn visible_rect(&self) -> PlaneRect {
        PlaneRect::new_unchecked(
            self.visible_x as usize,
            self.visible_y as usize,
            self.visible_width as usize,
            self.visible_height as usize,
        )
    }

    /// Returns the visible or active block size.
    #[inline]
    pub const fn visible_size(&self) -> PlaneSize {
        PlaneSize::new_unchecked(self.visible_width as usize, self.visible_height as usize)
    }

    /// Returns the borrowed sample buffer starting at coded `(0, 0)`.
    #[inline]
    pub const fn samples(&self) -> &[T] {
        self.samples
    }

    /// Consumes the view, returning the sample slice from coded `(0, 0)` with `'a`.
    #[inline]
    pub fn into_samples(self) -> &'a mut [T] {
        self.samples
    }

    /// Returns the mutable sample buffer starting at coded `(0, 0)`.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub fn samples_mut(&mut self) -> &mut [T] {
        self.samples
    }

    /// Returns `(samples, stride)` for an in-place block predictor.
    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub fn prediction_target(&mut self) -> (&mut [T], usize) {
        (self.samples, self.stride_samples as usize)
    }

    /// Adds `residual` to `prediction` and writes `Clip1`-clamped samples into this block target.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn add_block_residual_with(
        &mut self,
        backend: SimdBackend,
        bit_depth: BitDepth,
        prediction: &[T],
        residual: &[i32],
    ) -> Result<()> {
        let stride = self.stride_samples as usize;
        let start = (self.visible_y as usize) * stride + (self.visible_x as usize);
        let dst = if start == 0 {
            &mut *self.samples
        } else {
            self.samples.get_mut(start..).unwrap_or(&mut [])
        };
        crate::reconstruct::add_block_residual_into_rows_with(
            backend,
            prediction,
            residual,
            bit_depth,
            dst,
            stride,
            self.visible_width as usize,
            self.visible_height as usize,
        )
    }

    /// Borrows this plane immutably as a `PlaneSlice`.
    #[inline]
    pub fn as_plane_ref(&self) -> PlaneSlice<'_, T> {
        PlaneSlice::from_parts(
            self.samples,
            self.stride_samples(),
            self.storage_size(),
            self.visible_rect(),
        )
    }
}

fn validate_frame_planes(
    info: DecodedFrameInfo,
    y_visible: PlaneSize,
    u_visible: Option<PlaneSize>,
    v_visible: Option<PlaneSize>,
) -> Result<()> {
    let luma_visible = info.visible_luma_rect().size();
    let chroma_visible = info.pixel_format().chroma_size(luma_visible)?;
    for (plane, expected, actual) in [
        (PlaneId::Y, Some(luma_visible), Some(y_visible)),
        (PlaneId::U, chroma_visible, u_visible),
        (PlaneId::V, chroma_visible, v_visible),
    ] {
        match (expected, actual) {
            (None, Some(_)) => return Err(ReconError::UnexpectedChromaPlane { plane }),
            (Some(_), None) => return Err(ReconError::MissingChromaPlane { plane }),
            (Some(expected), Some(actual)) if actual != expected => {
                return Err(ReconError::PlaneSizeMismatch {
                    plane,
                    expected: expected.into(),
                    actual: actual.into(),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Borrowed immutable view over a full decoded frame.
#[derive(Clone, Copy, Debug)]
pub struct FrameRef<'a, T: ReconSample> {
    info: DecodedFrameInfo,
    y: PlaneSlice<'a, T>,
    u: Option<PlaneSlice<'a, T>>,
    v: Option<PlaneSlice<'a, T>>,
}

impl<'a, T: ReconSample> FrameRef<'a, T> {
    /// Builds a frame view after validating plane presence and visible geometry.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(
        info: DecodedFrameInfo,
        y: PlaneSlice<'a, T>,
        u: Option<PlaneSlice<'a, T>>,
        v: Option<PlaneSlice<'a, T>>,
    ) -> Result<Self> {
        validate_frame_planes(
            info,
            y.visible_size(),
            u.as_ref().map(PlaneSlice::visible_size),
            v.as_ref().map(PlaneSlice::visible_size),
        )?;
        Ok(Self { info, y, u, v })
    }

    pub(crate) const fn from_parts(
        info: DecodedFrameInfo,
        y: PlaneSlice<'a, T>,
        u: Option<PlaneSlice<'a, T>>,
        v: Option<PlaneSlice<'a, T>>,
    ) -> Self {
        Self { info, y, u, v }
    }

    /// Returns the decoded frame metadata.
    pub const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    /// Returns the luma plane view.
    pub const fn y(&self) -> PlaneSlice<'a, T> {
        self.y
    }

    /// Returns the U plane view when present.
    pub const fn u(&self) -> Option<PlaneSlice<'a, T>> {
        self.u
    }

    /// Returns the V plane view when present.
    pub const fn v(&self) -> Option<PlaneSlice<'a, T>> {
        self.v
    }

    /// Returns a plane view by identifier.
    pub const fn plane(&self, plane: PlaneId) -> Option<PlaneSlice<'a, T>> {
        match plane {
            PlaneId::Y => Some(self.y),
            PlaneId::U => self.u,
            PlaneId::V => self.v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodedFrame, FramePlanes, OutputIndex, PixelFormat};

    fn size(w: usize, h: usize) -> PlaneSize {
        PlaneSize::new(w, h).unwrap()
    }
    fn rect(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
        PlaneRect::new(x, y, w, h).unwrap()
    }
    fn info(format: PixelFormat, coded: PlaneSize, visible: PlaneRect) -> DecodedFrameInfo {
        DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, format, coded, visible).unwrap()
    }

    #[test]
    fn plane_slice_and_plane_mut_roundtrip_and_validate() {
        let mut samples = [0_u8, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23];
        let view = PlaneSlice::new(&samples, 4, rect(1, 1, 2, 2)).unwrap();
        assert_eq!(view.visible_size(), size(2, 2));
        assert_eq!(view.samples().as_ptr(), samples.as_ptr());
        assert_eq!(
            view.visible_rows().collect::<Vec<_>>(),
            vec![&[11, 12][..], &[21, 22][..]]
        );
        assert!(matches!(
            PlaneSlice::new(&samples[..6], 2, rect(0, 0, 3, 2)),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            PlaneSlice::new(&samples[..6], 3, rect(0, 0, 3, 3)),
            Err(ReconError::BufferLengthMismatch { .. })
        ));

        let mut mut_view = PlaneMut::new(&mut samples, 4, rect(1, 1, 2, 2)).unwrap();
        let (buf, stride) = mut_view.prediction_target();
        buf[stride + 1..stride + 3].copy_from_slice(&[0, 1]); // splot-copy-ok: test PlaneMut row write
        buf[2 * stride + 1..2 * stride + 3].copy_from_slice(&[10, 11]); // splot-copy-ok: test PlaneMut row write
        assert_eq!(
            mut_view.as_plane_ref().visible_rows().collect::<Vec<_>>(),
            vec![&[0, 1][..], &[10, 11][..]]
        );
        mut_view
            .add_block_residual_with(
                crate::test_backend(),
                BitDepth::Eight,
                &[5, 6, 7, 8],
                &[1, 2, -2, 10],
            )
            .unwrap();
        assert_eq!(
            mut_view.as_plane_ref().visible_rows().collect::<Vec<_>>(),
            vec![&[6, 8][..], &[5, 18][..]]
        );
        assert_eq!(
            (samples[0], samples[1], samples[4], samples[8]),
            (0, 1, 10, 20)
        );
        let partial = PlaneSlice::from_published_strided(&samples[..8], 4, 4, 3, 2).unwrap();
        assert_eq!(
            partial.visible_rows().collect::<Vec<_>>(),
            vec![&[0, 1, 2, 3][..], &[10, 6, 8, 13][..]]
        );
        let max_stride =
            PlaneSlice::from_published_padded(&[7u8, 8], 1, usize::MAX, 1, 1, 1, 0).unwrap();
        assert_eq!(max_stride.row(0), &[8]);
    }

    #[test]
    fn frame_ref_borrows_and_validates_chroma_presence() {
        let mk =
            |w, h, v: u8| Plane::from_vec(size(w, h), w, rect(0, 0, w, h), vec![v; w * h]).unwrap();
        let fi = info(PixelFormat::Yuv420, size(4, 4), rect(0, 0, 4, 4));
        let frame = DecodedFrame::try_new(
            fi,
            FramePlanes::new(mk(4, 4, 7), Some(mk(2, 2, 8)), Some(mk(2, 2, 9))),
        )
        .unwrap();
        let view = frame.as_frame_ref();
        assert_eq!(view.y().samples().as_ptr(), frame.y().samples().as_ptr());
        assert_eq!(view.u().map(|p| p.visible_size()), Some(size(2, 2)));
        assert!(matches!(
            FrameRef::new(fi, view.y(), None, None),
            Err(ReconError::MissingChromaPlane { plane: PlaneId::U })
        ));
        let mono = info(PixelFormat::Monochrome, size(4, 4), rect(0, 0, 4, 4));
        assert!(matches!(
            FrameRef::new(mono, view.y(), view.u(), None),
            Err(ReconError::UnexpectedChromaPlane { plane: PlaneId::U })
        ));
    }
}
