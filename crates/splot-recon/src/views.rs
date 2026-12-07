// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical borrowed plane and frame views (`PlaneSlice`, `PlaneMut`, `FrameRef`).
//!
//! Feature tracking: `INFRA-ZERO-COPY-MEDIA-POLICY`.

use crate::{
    BitDepth, DecodedFrameInfo, Plane, PlaneId, PlaneRect, PlaneSize, ReconError, ReconSample,
    Result,
};
use splot_core::simd::SimdBackend;

/// Validates that `visible_rect` fits in a borrowed sample buffer at `stride_samples`.
fn validate_plane_view(
    samples_len: usize,
    stride_samples: usize,
    visible_rect: PlaneRect,
) -> Result<()> {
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
    Ok(())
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

/// Canonical immutable view over a decoded or reference plane, with optional padded borders
/// and progressive readable-row prefix.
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

/// Backward-compatible alias for [`PlaneSlice`].
pub type PlaneRef<'a, T> = PlaneSlice<'a, T>;

impl<'a, T: ReconSample> PlaneSlice<'a, T> {
    /// Borrows `samples` as an immutable plane view over `visible_rect`.
    ///
    /// # Errors
    /// Returns [`ReconError`] when stride is too small, arithmetic overflows, or the visible
    /// rectangle falls outside `samples`.
    pub fn new(samples: &'a [T], stride_samples: usize, visible_rect: PlaneRect) -> Result<Self> {
        validate_plane_view(samples.len(), stride_samples, visible_rect)?;
        let storage_size = PlaneSize::new(
            visible_rect.x() + visible_rect.width(),
            visible_rect.y() + visible_rect.height(),
        )?;
        Ok(Self::from_parts(
            samples,
            stride_samples,
            storage_size,
            visible_rect,
        ))
    }

    /// Borrows a contiguous row-major `width * height` sample buffer.
    ///
    /// # Errors
    /// Returns [`ReconError`] when a dimension is zero or `samples.len() != width * height`.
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
    ///
    /// # Errors
    /// Returns [`ReconError`] when dimensions are zero, `stride < width`, or `samples` is short.
    #[inline]
    pub fn from_strided(
        samples: &'a [T],
        stride: usize,
        width: usize,
        height: usize,
    ) -> Result<Self> {
        Self::from_published_strided(samples, stride, width, height, height)
    }

    /// Borrows a full-geometry plane backed by an already-published row prefix.
    ///
    /// # Errors
    /// Returns [`ReconError`] when dimensions are zero, `readable_rows` is outside `1..=height`,
    /// `stride < width`, or `samples` cannot cover `readable_rows`.
    #[inline]
    pub fn from_published_strided(
        samples: &'a [T],
        stride: usize,
        width: usize,
        height: usize,
        readable_rows: usize,
    ) -> Result<Self> {
        Self::from_published_padded(samples, 0, stride, width, height, readable_rows, 0)
    }

    /// Borrows a full-geometry plane backed by an already-published padded backing buffer.
    ///
    /// # Errors
    /// Returns [`ReconError`] when dimensions are zero, `readable_rows` is outside `1..=height`,
    /// `stride < width`, or `backing` cannot cover `coded_origin` plus `readable_rows`.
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

    /// Borrows every row of a settled [`Plane`], or `None` for a vacant one.
    #[inline]
    pub fn of_plane(plane: &'a Plane<T>) -> Option<Self> {
        let size = plane.storage_size();
        (size.width() != 0 && size.height() != 0).then(|| plane.as_plane_ref())
    }

    /// Borrows already-validated parts without rechecking.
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
            let end = (coded_origin + (readable_rows as usize) * stride_samples).min(backing.len());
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

    /// Borrows already-validated settled plane parts with precomputed coded slice (branch-free).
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

    /// Borrows already-validated unbordered parts without rechecking.
    #[inline]
    pub(crate) const fn from_parts(
        samples: &'a [T],
        stride_samples: usize,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
    ) -> Self {
        Self {
            samples,
            backing: samples,
            origin_and_border: 0,
            stride_samples: crate::error::sat_u32(stride_samples),
            width: crate::error::sat_u32(storage_size.width()),
            height: crate::error::sat_u32(storage_size.height()),
            readable_rows: crate::error::sat_u32(storage_size.height()),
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

    /// Returns the sample offset of coded `(0, 0)` within [`Self::padded_samples`].
    #[inline]
    pub const fn coded_origin(&self) -> usize {
        (self.origin_and_border & ORIGIN_MASK) as usize
    }

    /// Returns the sample buffer starting at coded `(0, 0)`, including row stride padding.
    #[expect(clippy::inline_always, reason = "measured reference-plane hot path")]
    #[inline(always)]
    pub const fn samples(&self) -> &'a [T] {
        self.samples
    }

    /// Returns the full backing buffer, including any padded borders.
    #[inline]
    pub const fn padded_samples(&self) -> &'a [T] {
        self.backing
    }

    /// Iterates over visible rows, excluding stride padding.
    pub fn visible_rows(&self) -> PlaneRefRows<'a, T> {
        PlaneRefRows {
            samples: self.samples(),
            stride_samples: self.stride_samples(),
            visible_rect: self.visible_rect(),
            next_row: 0,
        }
    }

    /// Reads `ref[row][col]`, clamping to readable rows and storage width.
    #[inline]
    pub fn sample(&self, row: usize, col: usize) -> i32 {
        let row = row.min(self.readable_rows().saturating_sub(1));
        let col = col.min(self.width().saturating_sub(1));
        i32::from(self.samples()[row * self.stride_samples() + col].to_u16())
    }

    /// Row `row` of the view (`width()` samples), clamped like [`Self::sample`].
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

    /// Returns `[stride, width, readable_rows, samples_len]` for interior kernel fast-path checks.
    #[expect(clippy::inline_always, reason = "measured reference-plane hot path")]
    #[inline(always)]
    pub(crate) fn geometry(&self) -> [usize; 4] {
        [
            self.stride_samples(),
            self.width(),
            self.readable_rows(),
            self.samples().len(),
        ]
    }

    /// Returns the coded samples from `row` onward and the row stride.
    #[inline]
    pub(crate) fn rows_from(&self, row: usize) -> Option<(&'a [T], usize)> {
        let stride = self.stride_samples();
        Some((self.samples().get(row * stride..)?, stride))
    }

    /// Cold-path direct read over padded borders: returns `(backing, stride, origin)` when
    /// `(col..col+cols) x (row..row+rows)` (with `reach_cols` horizontal SIMD reach) is
    /// AV2 `Clip3`-equivalent under `bounds` inside the allocated padded borders.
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

    #[expect(clippy::inline_always, reason = "measured reference-plane hot path")]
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

    /// Reinterprets an 8-bit plane view as `u8` samples.
    #[expect(clippy::inline_always, reason = "measured reference-plane hot path")]
    #[inline(always)]
    pub(crate) fn as_u8(&self) -> Option<PlaneSlice<'a, u8>> {
        self.cast_samples(T::u8_slice(self.samples), T::u8_slice(self.backing))
    }

    /// Reinterprets a 16-bit plane view as `u16` samples.
    #[expect(clippy::inline_always, reason = "measured reference-plane hot path")]
    #[inline(always)]
    pub(crate) fn as_u16(&self) -> Option<PlaneSlice<'a, u16>> {
        self.cast_samples(T::u16_slice(self.samples), T::u16_slice(self.backing))
    }
}

/// Iterator over visible rows of a [`PlaneSlice`].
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
    ///
    /// # Errors
    /// Returns [`ReconError`] when stride is too small, arithmetic overflows, or `visible_rect`
    /// falls outside `samples`.
    pub fn new(
        samples: &'a mut [T],
        stride_samples: usize,
        visible_rect: PlaneRect,
    ) -> Result<Self> {
        validate_plane_view(samples.len(), stride_samples, visible_rect)?;
        let storage_size = PlaneSize::new(
            visible_rect.x() + visible_rect.width(),
            visible_rect.y() + visible_rect.height(),
        )?;
        Ok(Self::from_parts(
            samples,
            stride_samples,
            storage_size,
            visible_rect,
        ))
    }

    /// Borrows already-validated parts without rechecking.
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
    #[expect(clippy::inline_always, reason = "measured workspace hot path")]
    #[inline(always)]
    pub fn samples_mut(&mut self) -> &mut [T] {
        self.samples
    }

    /// Returns `(samples, stride)` for an in-place block predictor.
    #[expect(clippy::inline_always, reason = "measured block prediction hot path")]
    #[inline(always)]
    pub fn prediction_target(&mut self) -> (&mut [T], usize) {
        (self.samples, self.stride_samples as usize)
    }

    /// Adds `residual` to `prediction` and writes `Clip1`-clamped samples into this block target.
    ///
    /// # Errors
    /// Returns [`ReconError`] on bit-depth/type mismatch, out-of-range prediction samples, or
    /// short buffers.
    #[inline]
    pub fn add_block_residual_with(
        &mut self,
        backend: SimdBackend,
        bit_depth: BitDepth,
        prediction: &[T],
        residual: &[i32],
    ) -> Result<()> {
        crate::reconstruct::add_block_residual_into_rows_with(
            backend,
            prediction,
            residual,
            bit_depth,
            self.samples,
            self.stride_samples as usize,
            self.visible_width as usize,
            self.visible_height as usize,
        )
    }

    /// Borrows this plane immutably as a [`PlaneSlice`].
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

/// Validates view plane presence and visible geometry against frame metadata.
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
    ///
    /// # Errors
    /// Returns [`ReconError`] when chroma plane presence or visible sizes disagree with `info`.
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

    /// Builds a frame view from already-validated parts.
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
        buf[stride + 1..stride + 3].copy_from_slice(&[0, 1]);
        buf[2 * stride + 1..2 * stride + 3].copy_from_slice(&[10, 11]);
        assert_eq!(
            mut_view.as_plane_ref().visible_rows().collect::<Vec<_>>(),
            vec![&[0, 1][..], &[10, 11][..]]
        );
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
