// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Mutable current-frame reconstruction workspace.

use core::mem;
use core::ops::Range;
use std::sync::Arc;

use crate::intra_dc_math::validate_sample_type;
use crate::{
    DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, FrameRef, IntraRectBlockSize,
    PixelFormat, Plane, PlaneId, PlaneMut, PlaneRect, PlaneRefRows, PlaneSize, PlaneSlice,
    ReconError, ReconSample, Result,
};
use splot_core::simd::SimdBackend;

mod owned_rect;
#[path = "workspace_edges.rs"]
mod workspace_edges;
#[path = "workspace_interintra.rs"]
mod workspace_interintra;
#[path = "workspace_intra_dc.rs"]
mod workspace_intra_dc;
#[path = "workspace_rows.rs"]
mod workspace_rows;
use crate::plane_buf::PlaneSamples;
pub use owned_rect::OwnedFrameRect;
pub use workspace_edges::CurrentFrameIntraEdges;
pub use workspace_interintra::{
    InterIntraMode, wedge_mask_into_with, wedge_mask_rows, wedge_mask_unit,
};
pub use workspace_rows::IntraBlockFrame;

/// Raw mutable padded plane backing parts: `(backing, backing_len, coded_origin, stride, size, border)`.
pub type PaddedPlaneMut<T> = (core::ptr::NonNull<T>, usize, usize, usize, PlaneSize, u16);

#[inline]
fn copy_u16_narrow_simd<S: fearless_simd::Simd>(simd: S, target: &mut [u8], samples: &[u16]) {
    use fearless_simd::{prelude::*, u16x8};
    let (chunks, tail) = target.as_chunks_mut::<16>();
    let (sources, source_tail) = samples.as_chunks::<16>();
    let narrow = |lanes: &[u16; 16]| {
        let (low, high) = lanes.split_at(8);
        u16x8::from_slice(simd, low)
            .narrow(u16x8::from_slice(simd, high))
            .to_array()
    };
    for (target, source) in chunks.iter_mut().zip(sources) {
        *target = narrow(source);
    }
    if !tail.is_empty() {
        let mut padded = [0; 16];
        padded[..tail.len()].copy_from_slice(source_tail); // splot-copy-ok: zero-padded last chunk of a narrowed row
        tail.copy_from_slice(&narrow(&padded)[..tail.len()]); // splot-copy-ok: narrowed last chunk into the frame row
    }
}

/// Mutable current-frame reconstruction workspace owning checked plane storage.
#[derive(Debug)]
pub struct CurrentFrameWorkspace<T: ReconSample> {
    info: DecodedFrameInfo,
    y: CurrentFramePlane<T>,
    u: Option<CurrentFramePlane<T>>,
    v: Option<CurrentFramePlane<T>>,
    intra_prediction_scratch: IntraPredictionScratch<T>,
    kernels: crate::KernelSelection,
}

/// Selects one of the two reusable current-frame intra-prediction buffers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntraPredictionScratchBuffer {
    /// Primary prediction storage used by every intra mode.
    Primary,
    /// Secondary prediction storage used while blending two predictors.
    Secondary,
}

/// Two reusable prediction buffers owned by one reconstruction task.
#[derive(Debug, Eq, PartialEq)]
pub struct IntraPredictionScratch<T: ReconSample> {
    buffers: [Vec<T>; 2],
}

impl<T: ReconSample> IntraPredictionScratch<T> {
    /// Creates empty reusable prediction buffers.
    pub const fn new() -> Self {
        Self {
            buffers: [Vec::new(), Vec::new()],
        }
    }

    /// Creates two reusable prediction buffers with equal initial capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buffers: core::array::from_fn(|_| Vec::with_capacity(capacity)),
        }
    }

    /// Takes one prediction buffer of `sample_count` samples from this scratch owner.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn take_buffer(
        &mut self,
        slot: IntraPredictionScratchBuffer,
        plane: PlaneId,
        sample_count: usize,
    ) -> Result<Vec<T>> {
        if sample_count > MAX_INTRA_PREDICTION_SAMPLES {
            return Err(ReconError::InvalidBounds {
                context: "intra prediction scratch exceeds max block",
            });
        }
        let mut buffer = mem::take(self.buffer_mut(slot));
        if buffer.capacity() < sample_count {
            buffer
                .try_reserve_exact(sample_count - buffer.len())
                .map_err(|_| ReconError::WorkspaceAllocationFailed {
                    plane,
                    context: "intra prediction scratch",
                })?;
        }
        buffer.resize(sample_count, T::default());
        Ok(buffer)
    }

    /// Returns a prediction buffer to this scratch owner for reuse.
    pub fn recycle_buffer(&mut self, slot: IntraPredictionScratchBuffer, buffer: Vec<T>) {
        *self.buffer_mut(slot) = buffer;
    }

    fn buffer_mut(&mut self, slot: IntraPredictionScratchBuffer) -> &mut Vec<T> {
        match slot {
            IntraPredictionScratchBuffer::Primary => &mut self.buffers[0],
            IntraPredictionScratchBuffer::Secondary => &mut self.buffers[1],
        }
    }
}

impl<T: ReconSample> Default for IntraPredictionScratch<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
pub(crate) struct CurrentFramePlaneRect<'a, T: ReconSample> {
    plane: PlaneId,
    storage_size: PlaneSize,
    rect: PlaneRect,
    stride: usize,
    samples: &'a mut [T],
}

impl<T: ReconSample> CurrentFramePlaneRect<'_, T> {
    fn rect_rows(&self, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        ensure_rect_in_storage(self.plane, self.storage_size, rect)?;
        ensure_surface_rect(self.plane, self.rect, rect)?;
        let local = PlaneRect::new(
            rect.x(),
            rect.y() - self.rect.y(),
            rect.width(),
            rect.height(),
        )?;
        Ok(
            PlaneSlice::from_parts(self.samples, self.stride, self.storage_size, local)
                .visible_rows(),
        )
    }
}

#[inline]
fn contiguous_span<T>(
    samples: &mut [T],
    stride: usize,
    local_x: usize,
    local_y: usize,
    rect: PlaneRect,
) -> Result<(&mut [T], usize)> {
    let (base, end) = local_y
        .checked_mul(stride)
        .and_then(|start| start.checked_add(local_x))
        .and_then(|base| {
            let last = base.checked_add((rect.height() - 1).checked_mul(stride)?)?;
            Some((base, last.checked_add(rect.width())?))
        })
        .ok_or(ReconError::ArithmeticOverflow {
            context: "contiguous target span",
        })?;
    let available = samples.len();
    let target = samples
        .get_mut(base..end)
        .ok_or(ReconError::BufferLengthMismatch {
            expected: end,
            actual: available,
        })?;
    Ok((target, stride))
}

fn ensure_surface_rect(_plane: PlaneId, band: PlaneRect, rect: PlaneRect) -> Result<()> {
    if rect_is_within(rect, band) {
        Ok(())
    } else {
        Err(ReconError::InvalidBounds {
            context: "workspace row band rectangle",
        })
    }
}

/// Exclusive Y/U/V storage for one rectangular current-frame region.
#[derive(Debug)]
pub struct CurrentFrameRect<'a, T: ReconSample> {
    info: DecodedFrameInfo,
    kernels: crate::KernelSelection,
    y: CurrentFramePlaneRect<'a, T>,
    u: Option<CurrentFramePlaneRect<'a, T>>,
    v: Option<CurrentFramePlaneRect<'a, T>>,
}

impl<'storage, T: ReconSample> CurrentFrameRect<'storage, T> {
    /// Returns the decoded-frame metadata for this rectangle.
    pub const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    /// Returns the luma rectangle in global plane coordinates.
    pub const fn luma_rect(&self) -> PlaneRect {
        self.y.rect
    }

    fn plane(&self, plane: PlaneId) -> Result<&CurrentFramePlaneRect<'storage, T>> {
        select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref())
    }

    fn plane_mut(&mut self, plane: PlaneId) -> Result<&mut CurrentFramePlaneRect<'storage, T>> {
        plane
            .select(&mut self.y, self.u.as_mut(), self.v.as_mut())
            .ok_or(ReconError::MissingChromaPlane { plane })
    }
}

/// Checked reconstruction target backed by a whole frame or one exclusive rectangle.
#[derive(Debug)]
pub enum CurrentFrameSurface<'surface, 'storage, T: ReconSample> {
    /// Existing ordered reconstruction over the complete current frame.
    Frame(&'surface mut CurrentFrameWorkspace<T>),
    /// Reconstruction over one exclusive rectangular frame region.
    Rect(&'surface mut CurrentFrameRect<'storage, T>),
    /// Reconstruction over one caller-owned rectangular frame region.
    OwnedRect(&'surface mut OwnedFrameRect<T>),
}

struct CurrentFrameResidualTarget<'surface, T: ReconSample> {
    samples: &'surface mut [T],
    stride: usize,
    base: usize,
    rect: PlaneRect,
    max_sample: u16,
}

impl<T: ReconSample> CurrentFrameResidualTarget<'_, T> {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn add_row(&mut self, backend: SimdBackend, row: usize, residual: &[i32]) {
        let target_start = self.base + row * self.stride;
        let samples = &mut self.samples[target_start..target_start + self.rect.width()];
        debug_assert!(residual.len() >= samples.len());
        crate::reconstruct::add_residual_in_place_with(
            backend,
            samples,
            residual,
            i32::from(self.max_sample),
        );
    }
}

impl<T: ReconSample> CurrentFrameSurface<'_, '_, T> {
    /// Returns the decoded-frame metadata for this target.
    pub fn info(&self) -> DecodedFrameInfo {
        match self {
            Self::Frame(workspace) => workspace.info(),
            Self::Rect(rect) => rect.info(),
            Self::OwnedRect(rect) => rect.info(),
        }
    }

    /// The kernels of the decode this target reconstructs for.
    pub fn kernels(&self) -> crate::KernelSelection {
        match self {
            Self::Frame(workspace) => workspace.kernels(),
            Self::Rect(rect) => rect.kernels,
            Self::OwnedRect(rect) => rect.kernels(),
        }
    }

    /// Returns the complete frame-plane storage size.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn plane_storage_size(&self, plane: PlaneId) -> Result<PlaneSize> {
        match self {
            Self::Frame(workspace) => Ok(workspace.plane(plane)?.storage_size()),
            Self::Rect(rect) => Ok(rect.plane(plane)?.storage_size),
            Self::OwnedRect(rect) => rect.plane_storage_size(plane),
        }
    }

    /// Iterates over a checked target-local rectangle using global coordinates.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        match self {
            Self::Frame(workspace) => workspace.rect_rows(plane, rect),
            Self::Rect(surface) => surface.plane(plane)?.rect_rows(rect),
            Self::OwnedRect(surface) => surface.rect_rows(plane, rect),
        }
    }

    #[cfg(test)]
    pub(crate) fn write_rect(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
        samples: &[T],
        row_stride_samples: usize,
    ) -> Result<()> {
        self.write_rect_with(
            crate::test_backend(),
            plane,
            rect,
            samples,
            row_stride_samples,
        )
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn resolve_plane_target_mut(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
    ) -> Result<(&mut [T], usize, (usize, usize))> {
        let (samples, stride, local_x, local_y) = match self {
            Self::Frame(workspace) => {
                let target = workspace.plane_mut(plane)?;
                let stride = target.stride_samples();
                let local_y = target.band_row(rect.y(), rect.height())?;
                (&mut target.samples[..], stride, rect.x(), local_y)
            }
            Self::Rect(surface) => {
                let target = surface.plane_mut(plane)?;
                ensure_surface_rect(target.plane, target.rect, rect)?;
                (
                    &mut target.samples[..],
                    target.stride,
                    rect.x(),
                    rect.y() - target.rect.y(),
                )
            }
            Self::OwnedRect(surface) => {
                let (region, samples) = surface.plane_region_mut(plane)?;
                ensure_surface_rect(region.plane, region.rect, rect)?;
                (
                    samples,
                    region.rect.width(),
                    rect.x() - region.rect.x(),
                    rect.y() - region.rect.y(),
                )
            }
        };
        Ok((samples, stride, (local_x, local_y)))
    }

    #[expect(clippy::type_complexity, clippy::inline_always)]
    #[inline(always)]
    fn resolve_clipped_target_mut(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
    ) -> Result<(&mut [T], usize, (usize, usize), PlaneRect)> {
        let storage = self.plane_storage_size(plane)?;
        let rect = clamp_rect_to_storage(plane, storage, rect)?;
        let (samples, stride, local) = self.resolve_plane_target_mut(plane, rect)?;
        Ok((samples, stride, local, rect))
    }

    /// Writes row-strided samples into a checked target rectangle using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        rect: PlaneRect,
        samples: &[T],
        row_stride_samples: usize,
    ) -> Result<()> {
        let max_sample = self.info().bit_depth().max_sample();
        let (target, target_stride, local, rect) = self.resolve_clipped_target_mut(plane, rect)?;
        write_rect_to_samples_with(
            backend,
            plane,
            (target, target_stride),
            rect,
            local,
            (samples, row_stride_samples),
            max_sample,
        )
    }

    /// Writes row-strided `u16` prediction samples directly into this surface using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_u16_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        rect: PlaneRect,
        samples: &[u16],
        row_stride_samples: usize,
    ) -> Result<()> {
        let max_sample = self.info().bit_depth().max_sample();
        let (target, stride, local, rect) = self.resolve_clipped_target_mut(plane, rect)?;
        validate_strided_source_len(rect, samples.len(), row_stride_samples)?;
        if crate::sample_range::u16_samples_exceed_with(backend, samples, max_sample) {
            for (sample_index, &sample) in samples.iter().enumerate() {
                T::try_from_u16(sample)?;
                if sample > max_sample {
                    return Err(ReconError::SampleOutOfRange {
                        plane,
                        sample_index,
                        value: sample,
                        max: max_sample,
                    });
                }
            }
        }
        copy_into_rect(
            target,
            stride,
            local,
            rect,
            (samples, row_stride_samples),
            |dst, src| copy_u16_samples(backend, dst, src),
        )
    }

    /// Runs `write` over contiguous storage for one exact target rectangle, or `Ok(None)` if clipped.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn with_contiguous_rect_mut<R>(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
        write: impl FnOnce(&mut [T], usize) -> Result<R>,
    ) -> Result<Option<R>> {
        let Some((samples, stride)) = self.contiguous_rect(plane, rect)? else {
            return Ok(None);
        };
        write(samples, stride).map(Some)
    }

    /// The target `Self::with_contiguous_rect_mut` runs its writer on, or `None` wherever that returns `Ok(None)` or an error.
    #[inline]
    pub fn rect_mut(&mut self, plane: PlaneId, rect: PlaneRect) -> Option<(&mut [T], usize)> {
        if let Self::Frame(workspace) = self {
            return workspace.plane_mut(plane).ok()?.rect_mut(rect);
        }
        self.contiguous_rect(plane, rect).ok()?
    }

    /// The `Self::rect_mut` targets of `rect` in both chroma planes, or `None` wherever either is `None`.
    #[inline]
    pub fn chroma_rects_mut(&mut self, rect: PlaneRect) -> Option<[(&mut [T], usize); 2]> {
        let surface = match self {
            Self::Frame(workspace) => {
                let (u, v) = (workspace.u.as_mut()?, workspace.v.as_mut()?);
                return Some([u.rect_mut(rect)?, v.rect_mut(rect)?]);
            }
            Self::OwnedRect(surface) => return surface.chroma_rects_mut(rect),
            Self::Rect(surface) => surface,
        };
        let storage = surface.plane(PlaneId::U).ok()?.storage_size;
        if clamp_rect_to_storage(PlaneId::U, storage, rect).ok()? != rect {
            return None;
        }
        let [u, v] = [surface.u.as_mut()?, surface.v.as_mut()?]
            .map(|target| (&mut target.samples[..], target.stride, 0, target.rect));
        let span = |(samples, stride, x0, band): (_, _, usize, PlaneRect)| {
            ensure_surface_rect(PlaneId::U, band, rect).ok()?;
            contiguous_span(samples, stride, rect.x() - x0, rect.y() - band.y(), rect).ok()
        };
        Some([span(u)?, span(v)?])
    }

    #[inline]
    fn contiguous_rect(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
    ) -> Result<Option<(&mut [T], usize)>> {
        let storage = self.plane_storage_size(plane)?;
        if clamp_rect_to_storage(plane, storage, rect)? != rect {
            return Ok(None);
        }
        let (samples, stride, (local_x, local_y)) = self.resolve_plane_target_mut(plane, rect)?;
        contiguous_span(samples, stride, local_x, local_y, rect).map(Some)
    }

    /// Writes one contiguous rectangular prediction block using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_rect_block_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        samples: &[T],
    ) -> Result<()> {
        self.write_rect_with(
            backend,
            plane,
            checked_sample_block_rect(plane, x, y, size, samples.len())?,
            samples,
            size.width(),
        )
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn add_residual_rect_block(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        residual: &[i32],
    ) -> Result<()> {
        self.add_residual_rect_block_with(crate::test_backend(), plane, x, y, size, residual)
    }

    /// Adds a contiguous signed residual block directly to reconstructed samples using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn add_residual_rect_block_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        residual: &[i32],
    ) -> Result<()> {
        let rect = checked_sample_block_rect(plane, x, y, size, residual.len())?;
        let source_stride = size.width();
        let mut target = self.residual_rect_target(plane, rect)?;
        let rows = residual
            .chunks_exact(source_stride)
            .take(target.rect.height());
        for (row, residual) in rows.enumerate() {
            target.add_row(backend, row, residual);
        }
        Ok(())
    }

    /// The samples of a residual block from its origin and their row stride, for a reconstruction added in place, after the same checks as `Self::add_residual_rect_block_with`; `None` when the block overhangs storage.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn residual_rect_mut(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
    ) -> Result<Option<(&mut [T], usize)>> {
        let rect = PlaneRect::new(x, y, size.width(), size.height())?;
        if let Self::Frame(workspace) = self {
            return Ok(workspace.plane_mut(plane)?.rect_mut(rect));
        }
        let target = self.residual_rect_target(plane, rect)?;
        if target.rect != rect {
            return Ok(None);
        }
        let stride = target.stride;
        Ok(target
            .samples
            .get_mut(target.base..)
            .map(|samples| (samples, stride)))
    }

    /// Adds an adjusted-size signed residual block directly to reconstructed samples using caller-selected `backend`, applying the AV2 § 7.15.4 sample duplication for a 64-sample transform side while writing.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn add_adjusted_residual_rect_block_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        residual: &[i32],
    ) -> Result<()> {
        if size.log2_width() < 6 && size.log2_height() < 6 {
            return self.add_residual_rect_block_with(backend, plane, x, y, size, residual);
        }
        let width_shift = usize::from(size.log2_width() == 6);
        let height_shift = usize::from(size.log2_height() == 6);
        let adjusted_width = size.width() >> width_shift;
        let adjusted_height = size.height() >> height_shift;
        let expected = adjusted_width * adjusted_height;
        if residual.len() != expected {
            return Err(ReconError::BufferLengthMismatch {
                expected,
                actual: residual.len(),
            });
        }
        let rect = PlaneRect::new(x, y, size.width(), size.height())?;
        let mut target = self.residual_rect_target(plane, rect)?;
        let mut duplicated = [0i32; 64];
        for row in 0..target.rect.height() {
            let source = &residual[(row >> height_shift) * adjusted_width..][..adjusted_width];
            if width_shift == 0 {
                target.add_row(backend, row, source);
                continue;
            }
            crate::inverse_transform_2d_outer::duplicate_columns_with(
                backend,
                source,
                &mut duplicated,
            );
            target.add_row(backend, row, &duplicated);
        }
        Ok(())
    }

    /// Adds one constant signed residual directly to a rectangular block using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn add_constant_residual_rect_block_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        residual: i32,
    ) -> Result<()> {
        let rect = PlaneRect::new(x, y, size.width(), size.height())?;
        let target = self.residual_rect_target(plane, rect)?;
        let (base, stride, width, height) = (
            target.base,
            target.stride,
            target.rect.width(),
            target.rect.height(),
        );
        if let Some(samples) = T::u8_slice_mut(&mut *target.samples) {
            crate::reconstruct::add_constant_u8_rows_with(
                backend,
                samples,
                (base, stride, width, height),
                residual,
            );
        } else if let Some(samples) = T::u16_slice_mut(&mut *target.samples) {
            crate::reconstruct::add_constant_u16_rows_with(
                backend,
                samples,
                (base, stride, width, height),
                residual,
                target.max_sample,
            );
        }
        Ok(())
    }

    #[inline]
    fn residual_rect_target(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
    ) -> Result<CurrentFrameResidualTarget<'_, T>> {
        let max_sample = self.info().bit_depth().max_sample();
        let (target, stride, (local_x, local_y), rect) =
            self.resolve_clipped_target_mut(plane, rect)?;
        let (span, stride) = contiguous_span(target, stride, local_x, local_y, rect)?;
        Ok(CurrentFrameResidualTarget {
            samples: span,
            stride,
            base: 0,
            rect,
            max_sample,
        })
    }
}

pub(crate) fn subsampled_rect(
    rect: PlaneRect,
    shift_x: u8,
    shift_y: u8,
    storage: PlaneSize,
) -> Result<PlaneRect> {
    let scale_x = 1usize << shift_x;
    let scale_y = 1usize << shift_y;
    let right = rect
        .x()
        .checked_add(rect.width())
        .ok_or(ReconError::ArithmeticOverflow {
            context: "rectangle surface chroma right edge",
        })?;
    let bottom = rect
        .y()
        .checked_add(rect.height())
        .ok_or(ReconError::ArithmeticOverflow {
            context: "rectangle surface chroma bottom edge",
        })?;
    let x = rect.x() / scale_x;
    let y = rect.y() / scale_y;
    PlaneRect::new(
        x,
        y,
        right.div_ceil(scale_x).min(storage.width()) - x,
        bottom.div_ceil(scale_y).min(storage.height()) - y,
    )
}

const MAX_INTRA_PREDICTION_SAMPLES: usize = 64 * 64;

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// The kernels the decoder of this frame selected.
    #[must_use]
    pub fn kernels(&self) -> crate::KernelSelection {
        self.kernels
    }

    /// Creates a workspace from decoded-frame metadata and an initial fill.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(info: DecodedFrameInfo, fill: T) -> Result<Self> {
        validate_sample_value(PlaneId::Y, 0, fill, info.bit_depth().max_sample())?;
        Self::with_planes(
            info,
            crate::KernelSelection::default(),
            Some(fill),
            &mut FramePlaneSamples::default(),
            true,
        )
    }

    fn with_planes(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        fill: Option<T>,
        recycled: &mut FramePlaneSamples<T>,
        extend_borders: bool,
    ) -> Result<Self> {
        validate_sample_type::<T>(info.bit_depth())?;
        let luma_size = info.storage_luma_size();
        let luma_rect = info.visible_luma_rect();
        let pool = recycled.pool.clone();
        let pool = pool.as_ref();
        let mut make = |plane, storage_size, visible_rect| {
            CurrentFramePlane::new(
                plane,
                storage_size,
                visible_rect,
                fill,
                recycled.take(plane),
                pool,
                extend_borders,
            )
        };
        let y = make(PlaneId::Y, luma_size, luma_rect)?;
        let (u, v) = match chroma_plane_geometry(info.pixel_format(), luma_size, luma_rect)? {
            None => (None, None),
            Some((size, rect)) => (
                Some(make(PlaneId::U, size, rect)?),
                Some(make(PlaneId::V, size, rect)?),
            ),
        };
        Ok(Self {
            info,
            y,
            u,
            v,
            intra_prediction_scratch: IntraPredictionScratch::new(),
            kernels,
        })
    }

    /// Returns the decoded-frame metadata used to construct the workspace.
    pub const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    /// Returns an immutable workspace plane by identifier.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn plane(&self, plane: PlaneId) -> Result<&CurrentFramePlane<T>> {
        select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref())
    }

    /// Borrows the workspace as an immutable `FrameRef` without copying.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn as_frame_ref(&self) -> Result<FrameRef<'_, T>> {
        let (y, u, v) = map_planes(
            &self.y,
            self.u.as_ref(),
            self.v.as_ref(),
            CurrentFramePlane::as_plane_ref,
        )?;
        Ok(FrameRef::from_parts(self.info, y, u, v))
    }

    /// Borrows all present planes mutably as disjoint `PlaneMut` views without copying.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn planes_mut(&mut self) -> Result<[Option<PlaneMut<'_, T>>; 3]> {
        let (y, u, v) = map_planes(
            &mut self.y,
            self.u.as_mut(),
            self.v.as_mut(),
            CurrentFramePlane::as_plane_mut,
        )?;
        Ok([Some(y), u, v])
    }

    /// Hands this workspace's sample buffers to the next frame that needs them.
    #[must_use]
    pub fn into_plane_samples(mut self) -> FramePlaneSamples<T> {
        FramePlaneSamples::new(
            self.y.samples.take(),
            self.u.as_mut().map(|plane| plane.samples.take()),
            self.v.as_mut().map(|plane| plane.samples.take()),
        )
    }

    /// Returns all backing samples for `plane`, including padding if present.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn samples(&self, plane: PlaneId) -> Result<&[T]> {
        let plane = self.plane(plane)?;
        plane.band_row(0, plane.storage_size.height())?;
        Ok(plane.samples())
    }

    /// Returns the single already-reconstructed sample at `(x, y)` in `plane`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn reconstructed_sample(&self, plane: PlaneId, x: usize, y: usize) -> Result<T> {
        self.plane(plane)?.reconstructed_sample(x, y)
    }

    /// Iterates over a checked rectangular region in `plane`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        self.plane(plane)?.rect_rows(rect)
    }

    /// Writes a single already-reconstructed sample at `(x, y)` in `plane`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn set_reconstructed_sample(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        value: T,
    ) -> Result<()> {
        self.fill_rect(plane, PlaneRect::new(x, y, 1, 1)?, value)
    }

    /// Fills a checked rectangular region in `plane` with `sample`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn fill_rect(&mut self, plane: PlaneId, rect: PlaneRect, sample: T) -> Result<()> {
        let max_sample = self.info.bit_depth().max_sample();
        let target = self.plane_mut(plane)?;
        validate_sample_value(plane, 0, sample, max_sample)?;
        target.fill_rect(rect, sample)
    }

    #[cfg(test)]
    pub(crate) fn write_rect(
        &mut self,
        plane: PlaneId,
        rect: PlaneRect,
        samples: &[T],
        row_stride_samples: usize,
    ) -> Result<()> {
        self.write_rect_with(
            crate::test_backend(),
            plane,
            rect,
            samples,
            row_stride_samples,
        )
    }

    /// Writes a checked rectangular region in `plane` from row-strided samples using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        rect: PlaneRect,
        samples: &[T],
        row_stride_samples: usize,
    ) -> Result<()> {
        let max = self.info.bit_depth().max_sample();
        self.plane_mut(plane)?
            .write_rect_with(backend, rect, samples, row_stride_samples, max)
    }

    /// Copies an already reconstructed source rectangle within one workspace plane in place.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn copy_rect_within_plane(
        &mut self,
        plane: PlaneId,
        source: PlaneRect,
        target: PlaneRect,
    ) -> Result<()> {
        let plane_mut = self.plane_mut(plane)?;
        plane_mut.ensure_rect(source)?;
        plane_mut.ensure_rect(target)?;
        if source.size() != target.size() {
            return Err(ReconError::InvalidBounds {
                context: "workspace copy source and target shape mismatch",
            });
        }

        let (src_local_y, dst_local_y) = (
            plane_mut.band_row(source.y(), source.height())?,
            plane_mut.band_row(target.y(), target.height())?,
        );
        let (stride, width, height) = (plane_mut.stride_samples(), source.width(), source.height());
        let samples = &mut plane_mut.samples;
        if src_local_y + height <= dst_local_y || dst_local_y + height <= src_local_y {
            let split = src_local_y.max(dst_local_y) * stride;
            let (low, high) = samples.split_at_mut(split);
            let (src_buf, src_base, dst_buf, dst_base) = if src_local_y < dst_local_y {
                (&*low, src_local_y * stride + source.x(), high, target.x())
            } else {
                (&*high, source.x(), low, dst_local_y * stride + target.x())
            };
            copy_disjoint_rect(src_buf, src_base, dst_buf, dst_base, stride, width, height);
            return Ok(());
        }
        let reverse = target.y() >= source.y();
        for index in 0..height {
            let row = if reverse { height - 1 - index } else { index };
            let src_start = (src_local_y + row) * stride + source.x();
            let dst_start = (dst_local_y + row) * stride + target.x();
            if src_start + width <= dst_start {
                let (head, tail) = samples.split_at_mut(dst_start);
                copy_row_samples(&mut tail[..width], &head[src_start..src_start + width]);
            } else if dst_start + width <= src_start {
                let (head, tail) = samples.split_at_mut(src_start);
                copy_row_samples(&mut head[dst_start..dst_start + width], &tail[..width]);
            } else {
                // splot-copy-ok: in-place overlap-safe IntrABC block copy
                samples.copy_within(src_start..src_start + width, dst_start);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn write_rect_block(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        samples: &[T],
    ) -> Result<()> {
        let rect = checked_sample_block_rect(plane, x, y, size, samples.len())?;
        self.write_rect(plane, rect, samples, size.width())
    }

    /// Writes a contiguous rectangular prediction block into `plane` using caller-selected `backend`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_rect_block_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        samples: &[T],
    ) -> Result<()> {
        self.write_rect_with(
            backend,
            plane,
            checked_sample_block_rect(plane, x, y, size, samples.len())?,
            samples,
            size.width(),
        )
    }

    /// Takes a reusable, initialized intra-prediction buffer from this workspace.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn take_intra_prediction_buffer(
        &mut self,
        slot: IntraPredictionScratchBuffer,
        plane: PlaneId,
        sample_count: usize,
    ) -> Result<Vec<T>> {
        self.intra_prediction_scratch
            .take_buffer(slot, plane, sample_count)
    }

    /// Returns an intra-prediction buffer to its reusable workspace slot.
    pub fn recycle_intra_prediction_buffer(
        &mut self,
        slot: IntraPredictionScratchBuffer,
        buffer: Vec<T>,
    ) {
        self.intra_prediction_scratch.recycle_buffer(slot, buffer);
    }

    /// Exchanges reusable intra-prediction storage with a reconstruction task.
    pub fn swap_intra_prediction_scratch(&mut self, scratch: &mut IntraPredictionScratch<T>) {
        mem::swap(&mut self.intra_prediction_scratch, scratch);
    }

    /// Freezes the workspace into an immutable decoded frame.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn freeze(mut self) -> Result<DecodedFrame<T>> {
        self.freeze_planes(true)
    }

    /// `Self::freeze` without the sample-range scan, for a decoder workspace: every AV2 writer ends in `Clip1` or copies in-range samples.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn freeze_in_place_clamped(&mut self) -> Result<DecodedFrame<T>> {
        self.freeze_planes(false)
    }

    /// Marks all planes' padded borders as already extended (e.g. via disjoint stripe writes).
    pub fn mark_borders_extended(&mut self) {
        for plane in [Some(&mut self.y), self.u.as_mut(), self.v.as_mut()]
            .into_iter()
            .flatten()
        {
            plane.borders_extended = plane.extend_borders;
        }
    }

    /// Borrows each present plane's raw padded backing parts for disjoint stripe publication.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn padded_planes_mut(&mut self) -> Result<[Option<PaddedPlaneMut<T>>; 3]> {
        fn part<T: ReconSample>(plane: &mut CurrentFramePlane<T>) -> Result<PaddedPlaneMut<T>> {
            plane.ensure_whole_plane()?;
            plane.borders_extended = false;
            let (origin, stride, size) = (plane.coded_origin, plane.stride, plane.storage_size);
            let border = if plane.extend_borders {
                plane.border
            } else {
                0
            };
            let coded_len = size.height() * stride;
            let (raw, len) = plane.samples.backing_mut_for_publication(origin, coded_len);
            Ok((raw, len, origin, stride, size, border))
        }
        Ok([
            Some(part(&mut self.y)?),
            self.u.as_mut().map(part).transpose()?,
            self.v.as_mut().map(part).transpose()?,
        ])
    }

    fn freeze_planes(&mut self, scan: bool) -> Result<DecodedFrame<T>> {
        for plane in [Some(&mut self.y), self.u.as_mut(), self.v.as_mut()]
            .into_iter()
            .flatten()
        {
            plane.check_freeze()?;
            plane.extend_borders_if_needed();
        }
        let planes = FramePlanes::new(
            self.y.take_frozen(),
            self.u.as_mut().map(CurrentFramePlane::take_frozen),
            self.v.as_mut().map(CurrentFramePlane::take_frozen),
        );
        if let Err(error) = DecodedFrame::validate(self.info, &planes, scan) {
            let (y, u, v) = planes.into_parts();
            for (plane, frozen) in [
                (Some(&mut self.y), Some(y)),
                (self.u.as_mut(), u),
                (self.v.as_mut(), v),
            ] {
                if let (Some(plane), Some(frozen)) = (plane, frozen) {
                    let len = plane.storage_size.height() * plane.stride;
                    plane.samples =
                        PlaneSamples::owned_coded(frozen.into_samples(), plane.coded_origin, len);
                }
            }
            return Err(error);
        }
        #[cfg(any(debug_assertions, fuzzing))]
        assert!(
            scan || DecodedFrame::validate(self.info, &planes, true).is_ok(),
            "a decoder writer stored a sample above the bit depth"
        );
        Ok(DecodedFrame::from_validated(self.info, planes))
    }

    fn plane_mut(&mut self, plane: PlaneId) -> Result<&mut CurrentFramePlane<T>> {
        let p = plane
            .select(&mut self.y, self.u.as_mut(), self.v.as_mut())
            .ok_or(ReconError::MissingChromaPlane { plane })?;
        if p.borders_extended {
            p.borders_extended = false;
        }
        Ok(p)
    }
}

/// Does not implement `Clone`: it owns the plane sample buffer (see `docs/ARCHITECTURE.md`).
#[derive(Debug)]
pub struct CurrentFramePlane<T: ReconSample> {
    plane: PlaneId,
    storage_size: PlaneSize,
    visible_rect: PlaneRect,
    origin_y: usize,
    stride: usize,
    coded_origin: usize,
    border: u16,
    extend_borders: bool,
    borders_extended: bool,
    samples: PlaneSamples<T>,
    pool: Option<Arc<crate::PlanePool>>,
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn extend_borders_if_needed(&mut self) {
        if self.extend_borders && !self.borders_extended && self.border > 0 {
            let (stride, width, height, border, origin) = (
                self.stride,
                self.storage_size.width(),
                self.storage_size.height(),
                usize::from(self.border),
                self.coded_origin,
            );
            self.samples
                .with_backing_mut(origin, height * stride, |backing| {
                    crate::extend_plane_borders_slice(
                        backing, 0, stride, width, height, border, 0, height,
                    );
                });
            self.borders_extended = true;
        }
    }

    #[inline]
    fn rect_mut(&mut self, rect: PlaneRect) -> Option<(&mut [T], usize)> {
        if self.borders_extended {
            self.borders_extended = false;
        }
        let (stride, storage) = (self.stride, self.storage_size);
        let local_y = rect.y().checked_sub(self.origin_y)?;
        if rect.x().saturating_add(rect.width()) > storage.width()
            || rect.y().saturating_add(rect.height()) > storage.height()
        {
            return None;
        }
        let len = (rect.height() - 1) * stride + rect.width();
        let rows = self.samples.get_mut(local_y * stride + rect.x()..)?;
        Some((rows.get_mut(..len)?, stride))
    }
}

impl<T: ReconSample> Drop for CurrentFramePlane<T> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(self.samples.take());
        }
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn new(
        plane: PlaneId,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        fill: Option<T>,
        mut samples: crate::PlaneBuf<T>,
        pool: Option<&Arc<crate::PlanePool>>,
        extend_borders: bool,
    ) -> Result<Self> {
        visible_rect.ensure_within(storage_size).map_err(|_| {
            ReconError::WorkspaceRectOutOfBounds {
                plane,
                storage: storage_size.into(),
                rect: visible_rect.into(),
            }
        })?;

        let border = crate::PLANE_BORDER;
        let (stride_samples, required_samples, coded_origin) =
            Plane::<T>::padded_layout(storage_size, border)?;

        if let Some(pool) = pool
            && samples.capacity() < required_samples
        {
            // A buffer too small for this frame would be reallocated anyway, so
            // it goes back to the pool and a frame-sized spare comes out.
            pool.recycle(mem::take(&mut samples));
            samples = pool.take(required_samples);
        }
        samples.truncate(required_samples);
        let recycled = samples.len();
        samples
            .try_resize(required_samples, fill.unwrap_or_default())
            .map_err(|_| ReconError::WorkspaceAllocationFailed {
                plane,
                context: "sample buffer",
            })?;
        if let Some(fill) = fill {
            // A recycled buffer still holds the last frame's samples, which
            // `try_resize` only overwrites past the end of what it kept.
            samples[..recycled.min(required_samples)].fill(fill);
        }

        let coded_len = storage_size.height() * stride_samples;
        Ok(Self {
            pool: pool.map(Arc::clone),
            plane,
            storage_size,
            visible_rect,
            origin_y: 0,
            stride: stride_samples,
            coded_origin,
            border: border as u16,
            extend_borders,
            borders_extended: false,
            samples: PlaneSamples::owned_coded(samples, coded_origin, coded_len),
        })
    }

    /// Returns the plane identifier.
    pub const fn plane_id(&self) -> PlaneId {
        self.plane
    }

    /// Returns the full storage dimensions in samples.
    pub const fn storage_size(&self) -> PlaneSize {
        self.storage_size
    }

    /// Returns the storage stride in samples.
    pub const fn stride_samples(&self) -> usize {
        self.stride
    }

    /// Returns the visible decoded-output rectangle.
    pub const fn visible_rect(&self) -> PlaneRect {
        self.visible_rect
    }

    /// Returns the required backing sample count.
    pub fn required_samples(&self) -> usize {
        self.samples.backing_len()
    }

    /// Returns the backing allocation size in bytes for the sample type.
    pub fn allocation_bytes(&self) -> usize {
        self.samples.backing_len() * mem::size_of::<T>()
    }

    /// Returns all coded samples for this plane, from row `Self::origin_y` down.
    pub fn samples(&self) -> &[T] {
        &self.samples
    }

    /// Returns the already-reconstructed sample at `(x, y)` in this plane.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    #[inline]
    pub fn reconstructed_sample(&self, x: usize, y: usize) -> Result<T> {
        if x >= self.storage_size.width() || y >= self.storage_size.height() {
            return Err(ReconError::WorkspaceRectOutOfBounds {
                plane: self.plane,
                storage: self.storage_size.into(),
                rect: PlaneRect::new(x, y, 1, 1)?.into(),
            });
        }
        let index = self.sample_index(x, y)?;
        Ok(self.samples[index])
    }

    /// Borrows this plane's storage as an immutable `PlaneSlice` without copying.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn as_plane_ref(&self) -> Result<PlaneSlice<'_, T>> {
        self.ensure_whole_plane()?;
        Ok(PlaneSlice::from_parts(
            &self.samples,
            self.stride_samples(),
            self.storage_size,
            self.visible_rect,
        ))
    }

    fn as_plane_mut(&mut self) -> Result<PlaneMut<'_, T>> {
        self.ensure_whole_plane()?;
        if self.borders_extended {
            self.borders_extended = false;
        }
        let stride_samples = self.stride_samples();
        Ok(PlaneMut::from_parts(
            &mut self.samples,
            stride_samples,
            self.storage_size,
            self.visible_rect,
        ))
    }

    fn ensure_whole_plane(&self) -> Result<()> {
        let stride = self.stride_samples();
        if self.origin_y == 0 && self.samples.len() >= stride * self.storage_size.height() {
            return Ok(());
        }
        Err(ReconError::WorkspaceRectOutOfBounds {
            plane: self.plane,
            storage: self.storage_size.into(),
            rect: PlaneRect::new(0, 0, stride, self.storage_size.height())?.into(),
        })
    }

    /// Iterates over a checked rectangular region in this plane.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn rect_rows(&self, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> {
        self.ensure_rect(rect)?;
        let local = PlaneRect::new(
            rect.x(),
            rect.y() - self.origin_y,
            rect.width(),
            rect.height(),
        )?;
        Ok(PlaneSlice::from_parts(
            &self.samples,
            self.stride_samples(),
            self.storage_size,
            local,
        )
        .visible_rows())
    }

    fn fill_rect(&mut self, rect: PlaneRect, sample: T) -> Result<()> {
        let rect = self.clamp_rect_to_storage(rect)?;
        for row in rect.y()..rect.y() + rect.height() {
            let range = self.row_range(row, rect.x(), rect.width())?;
            self.samples[range].fill(sample);
        }
        Ok(())
    }

    fn write_rect_with(
        &mut self,
        backend: SimdBackend,
        rect: PlaneRect,
        samples: &[T],
        row_stride_samples: usize,
        max_sample: u16,
    ) -> Result<()> {
        let rect = self.clamp_rect_to_storage(rect)?;
        let stride_samples = self.stride_samples();
        let local_y = self.band_row(rect.y(), rect.height())?;
        write_rect_to_samples_with(
            backend,
            self.plane,
            (&mut self.samples, stride_samples),
            rect,
            (rect.x(), local_y),
            (samples, row_stride_samples),
            max_sample,
        )
    }

    fn check_freeze(&self) -> Result<()> {
        Plane::<T>::check_padded_buf(
            self.storage_size,
            self.stride_samples(),
            self.visible_rect,
            self.coded_origin,
            self.border,
            self.samples.backing_len(),
        )
    }

    fn take_frozen(&mut self) -> Plane<T> {
        let valid_border = if self.borders_extended {
            self.border
        } else {
            0
        };
        Plane::from_padded_checked_buf(
            self.storage_size,
            self.stride_samples(),
            self.visible_rect,
            self.coded_origin,
            valid_border,
            self.samples.take(),
        )
    }

    fn clamp_rect_to_storage(&self, rect: PlaneRect) -> Result<PlaneRect> {
        clamp_rect_to_storage(self.plane, self.storage_size, rect)
    }

    fn ensure_rect(&self, rect: PlaneRect) -> Result<()> {
        ensure_rect_in_storage(self.plane, self.storage_size, rect)?;
        self.band_row(rect.y(), rect.height()).map(|_| ())
    }

    #[inline]
    fn band_row(&self, y: usize, rows: usize) -> Result<usize> {
        let stride = self.stride_samples().max(1);
        let in_plane = y.saturating_add(rows) <= self.storage_size.height();
        match y.checked_sub(self.origin_y) {
            Some(local)
                if in_plane
                    && local.saturating_add(rows).saturating_mul(stride) <= self.samples.len() =>
            {
                Ok(local)
            }
            _ => Err(ReconError::WorkspaceRectOutOfBounds {
                plane: self.plane,
                storage: self.storage_size.into(),
                rect: PlaneRect::new(0, y, self.storage_size.width(), rows.max(1))?.into(),
            }),
        }
    }

    #[inline]
    fn sample_index(&self, x: usize, y: usize) -> Result<usize> {
        let row_start = self
            .band_row(y, 1)?
            .checked_mul(self.stride_samples())
            .ok_or(ReconError::ArithmeticOverflow {
                context: "current-frame workspace row offset",
            })?;
        let index = row_start
            .checked_add(x)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "current-frame workspace sample index",
            })?;
        if index < self.samples.len() {
            Ok(index)
        } else {
            Err(ReconError::WorkspaceRectOutOfBounds {
                plane: self.plane,
                storage: self.storage_size.into(),
                rect: PlaneRect::new(x, y, 1, 1)?.into(),
            })
        }
    }

    fn row_range(&self, row: usize, x: usize, width: usize) -> Result<Range<usize>> {
        let start = self.sample_index(x, row)?;
        let end = start
            .checked_add(width)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "current-frame workspace row range",
            })?;
        if end <= self.samples.len() {
            Ok(start..end)
        } else {
            Err(ReconError::WorkspaceRectOutOfBounds {
                plane: self.plane,
                storage: self.storage_size.into(),
                rect: PlaneRect::new(x, row, width, 1)?.into(),
            })
        }
    }
}

fn validate_sample_value<T: ReconSample>(
    plane: PlaneId,
    sample_index: usize,
    sample: T,
    max: u16,
) -> Result<()> {
    let value = sample.to_u16();
    if value > max {
        Err(ReconError::SampleOutOfRange {
            plane,
            sample_index,
            value,
            max,
        })
    } else {
        Ok(())
    }
}

fn chroma_plane_geometry(
    pixel_format: PixelFormat,
    coded_luma_size: PlaneSize,
    visible_luma_rect: PlaneRect,
) -> Result<Option<(PlaneSize, PlaneRect)>> {
    let Some(storage_size) = pixel_format.chroma_size(coded_luma_size)? else {
        return Ok(None);
    };
    let Some(visible_size) = pixel_format.chroma_size(visible_luma_rect.size())? else {
        return Ok(None);
    };

    let x = visible_luma_rect.x() >> pixel_format.subsampling_x();
    let y = visible_luma_rect.y() >> pixel_format.subsampling_y();
    Ok(Some((
        storage_size,
        PlaneRect::new(x, y, visible_size.width(), visible_size.height())?,
    )))
}

fn checked_sample_block_rect(
    _plane: PlaneId,
    x: usize,
    y: usize,
    size: IntraRectBlockSize,
    actual: usize,
) -> Result<PlaneRect> {
    if actual != size.sample_count() {
        return Err(ReconError::BufferLengthMismatch {
            expected: size.sample_count(),
            actual,
        });
    }
    PlaneRect::new(x, y, size.width(), size.height())
}

fn block_rect(x: usize, y: usize, size: IntraRectBlockSize) -> Result<PlaneRect> {
    PlaneRect::new(x, y, size.width(), size.height())
}

#[inline]
fn select_plane<'a, P>(
    plane: PlaneId,
    y: &'a P,
    u: Option<&'a P>,
    v: Option<&'a P>,
) -> Result<&'a P> {
    plane
        .select(y, u, v)
        .ok_or(ReconError::MissingChromaPlane { plane })
}

#[inline]
fn map_planes<I, O>(
    y: I,
    u: Option<I>,
    v: Option<I>,
    mut f: impl FnMut(I) -> Result<O>,
) -> Result<(O, Option<O>, Option<O>)> {
    Ok((f(y)?, u.map(&mut f).transpose()?, v.map(f).transpose()?))
}

#[inline]
fn clamp_rect_to_storage(plane: PlaneId, storage: PlaneSize, rect: PlaneRect) -> Result<PlaneRect> {
    if rect.x() >= storage.width() || rect.y() >= storage.height() {
        return Err(ReconError::WorkspaceRectOutOfBounds {
            plane,
            storage: storage.into(),
            rect: rect.into(),
        });
    }
    let width = rect.width().min(storage.width() - rect.x());
    let height = rect.height().min(storage.height() - rect.y());
    if width == rect.width() && height == rect.height() {
        Ok(rect)
    } else {
        PlaneRect::new(rect.x(), rect.y(), width, height)
    }
}

fn ensure_rect_in_storage(plane: PlaneId, storage: PlaneSize, rect: PlaneRect) -> Result<()> {
    if rect.is_within(storage) {
        Ok(())
    } else {
        Err(ReconError::WorkspaceRectOutOfBounds {
            plane,
            storage: storage.into(),
            rect: rect.into(),
        })
    }
}

fn rect_is_within(rect: PlaneRect, bounds: PlaneRect) -> bool {
    let Some(x) = rect.x().checked_sub(bounds.x()) else {
        return false;
    };
    let Some(y) = rect.y().checked_sub(bounds.y()) else {
        return false;
    };
    x.checked_add(rect.width())
        .is_some_and(|right| right <= bounds.width())
        && y.checked_add(rect.height())
            .is_some_and(|bottom| bottom <= bounds.height())
}

fn write_rect_to_samples_with<T: ReconSample>(
    backend: SimdBackend,
    plane: PlaneId,
    (target, target_stride_samples): (&mut [T], usize),
    rect: PlaneRect,
    local: (usize, usize),
    (samples, row_stride_samples): (&[T], usize),
    max_sample: u16,
) -> Result<()> {
    validate_write_source_with(
        backend,
        plane,
        rect,
        samples,
        row_stride_samples,
        target_stride_samples,
        max_sample,
    )?;
    let source = (samples, row_stride_samples);
    copy_into_rect(
        target,
        target_stride_samples,
        local,
        rect,
        source,
        copy_row_samples,
    )
}

#[inline]
fn copy_into_rect<T, S>(
    target: &mut [T],
    stride: usize,
    (local_x, local_y): (usize, usize),
    rect: PlaneRect,
    (samples, row_stride_samples): (&[S], usize),
    mut copy_row: impl FnMut(&mut [T], &[S]),
) -> Result<()> {
    let (target, _) = contiguous_span(target, stride, local_x, local_y, rect)?;
    for row in 0..rect.height() {
        let (source_start, target_start) = (row * row_stride_samples, row * stride);
        copy_row(
            &mut target[target_start..target_start + rect.width()],
            &samples[source_start..source_start + rect.width()],
        );
    }
    Ok(())
}

#[inline(always)]
fn copy_disjoint_rect<T: ReconSample>(
    src: &[T],
    src_base: usize,
    dst: &mut [T],
    dst_base: usize,
    stride: usize,
    width: usize,
    height: usize,
) {
    macro_rules! fixed {
        ($n:literal) => {
            for row in 0..height {
                if let (Some(s), Some(d)) = (
                    src.get(src_base + row * stride..)
                        .and_then(<[T]>::first_chunk::<$n>),
                    dst.get_mut(dst_base + row * stride..)
                        .and_then(<[T]>::first_chunk_mut::<$n>),
                ) {
                    *d = *s;
                }
            }
        };
    }
    match width {
        2 => fixed!(2),
        4 => fixed!(4),
        8 => fixed!(8),
        16 => fixed!(16),
        32 => fixed!(32),
        64 => fixed!(64),
        _ => {
            for row in 0..height {
                let s = src_base + row * stride;
                let d = dst_base + row * stride;
                copy_row_samples(&mut dst[d..d + width], &src[s..s + width]);
            }
        }
    }
}

fn copy_row_samples<T: ReconSample>(dst: &mut [T], src: &[T]) {
    debug_assert_eq!(dst.len(), src.len(), "rect row copy length mismatch");
    let len = dst.len();
    if std::mem::size_of_val(dst) >= 512 {
        // splot-copy-ok: full-width rows take the tuned library memcpy past the crossover.
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    let mut done = 0;
    macro_rules! step {
        ($($n:literal),+) => {
            $(if done + $n <= len { copy_fixed_chunk::<$n, T>(dst, src, done); done += $n; })+
        };
    }
    step!(256, 128, 64, 32, 16, 8, 4, 2);
    if done < len {
        dst[done] = src[done];
    }
}

#[inline]
fn copy_fixed_chunk<const N: usize, T: ReconSample>(dst: &mut [T], src: &[T], at: usize) {
    // splot-copy-ok: a fixed chunk length folds into inline vector loads and stores.
    dst[at..at + N].copy_from_slice(&src[at..at + N]);
}

fn copy_u16_samples<T: ReconSample>(backend: SimdBackend, target: &mut [T], samples: &[u16]) {
    if let Some(target) = T::u16_slice_mut(target) {
        copy_row_samples(target, samples);
    } else if let Some(target) = T::u8_slice_mut(target) {
        let len = target.len().min(samples.len());
        splot_core::with_simd!(backend, simd => {
            copy_u16_narrow_simd(simd, &mut target[..len], &samples[..len]);
        });
    }
}

fn validate_strided_source_len(
    rect: PlaneRect,
    samples_len: usize,
    row_stride_samples: usize,
) -> Result<()> {
    if row_stride_samples < rect.width() {
        return Err(ReconError::StrideTooSmall {
            stride_samples: row_stride_samples,
            storage_width: rect.width(),
        });
    }
    let expected = required_row_strided_samples(rect, row_stride_samples)?;
    if samples_len < expected {
        return Err(ReconError::BufferLengthMismatch {
            expected,
            actual: samples_len,
        });
    }
    Ok(())
}

fn validate_write_source_with<T: ReconSample>(
    backend: SimdBackend,
    plane: PlaneId,
    rect: PlaneRect,
    samples: &[T],
    row_stride_samples: usize,
    target_stride_samples: usize,
    max_sample: u16,
) -> Result<()> {
    validate_strided_source_len(rect, samples.len(), row_stride_samples)?;

    let global_target_base = rect
        .y()
        .checked_mul(target_stride_samples)
        .and_then(|start| start.checked_add(rect.x()))
        .ok_or(ReconError::ArithmeticOverflow {
            context: "current-frame workspace global target row offset",
        })?;
    if row_stride_samples == rect.width()
        && let Some(span) = rect.width().checked_mul(rect.height())
        && let Some(source) = samples.get(..span)
        && !crate::sample_range::samples_exceed_with(backend, source, max_sample)
    {
        return Ok(());
    }
    for row_index in 0..rect.height() {
        let source_start = row_index * row_stride_samples;
        let source_row = &samples[source_start..source_start + rect.width()];
        if crate::sample_range::samples_exceed_with(backend, source_row, max_sample) {
            let global_start = global_target_base + row_index * target_stride_samples;
            for (column, &sample) in source_row.iter().enumerate() {
                validate_sample_value(plane, global_start + column, sample, max_sample)?;
            }
        }
    }

    Ok(())
}

pub(crate) use crate::sample_range::samples_exceed;

fn required_row_strided_samples(rect: PlaneRect, row_stride_samples: usize) -> Result<usize> {
    let row_offset = rect
        .height()
        .checked_sub(1)
        .ok_or(ReconError::ZeroDimension {
            field: "workspace rectangle height",
        })?
        .checked_mul(row_stride_samples)
        .ok_or(ReconError::ArithmeticOverflow {
            context: "current-frame workspace source row span",
        })?;
    row_offset
        .checked_add(rect.width())
        .ok_or(ReconError::ArithmeticOverflow {
            context: "current-frame workspace source sample span",
        })
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod workspace_tests;
