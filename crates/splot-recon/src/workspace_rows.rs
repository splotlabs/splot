// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Write-through mutable row access to one current-frame block rectangle.

use super::{
    CurrentFramePlane, CurrentFramePlaneRect, CurrentFrameRect, CurrentFrameWorkspace,
    IntraPredictionScratch, block_rect, chroma_plane_geometry, chroma_region,
    ensure_rect_in_storage,
};
use crate::{
    BitDepth, DecodedFrameInfo, IntraRectBlockSize, PlaneId, PlaneMut, PlaneRect, PlaneSize,
    ReconError, ReconSample, Result,
};
use splot_core::simd::SimdBackend;

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// Creates a workspace over recycled plane storage without initializing samples.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn new_recycled(info: DecodedFrameInfo, kernels: crate::KernelSelection) -> Result<Self> {
        Self::with_planes(
            info,
            kernels,
            None,
            &mut crate::FramePlaneSamples::default(),
            true,
        )
    }

    /// Creates a workspace over retired plane buffers with explicit border-extension policy (`false` skips border extension on non-reference show-only frames while keeping uniform pool layout).
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn new_recycled_for_frame(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        recycled: &mut crate::FramePlaneSamples<T>,
        extend_borders: bool,
    ) -> Result<Self> {
        Self::with_planes(info, kernels, None, recycled, extend_borders)
    }

    /// Creates a band: each plane stores the rows of one `luma_rows` tall superblock row plus the one row above it, from row 0.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn new_band(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rows: usize,
        spare: Option<Self>,
    ) -> Result<Self> {
        crate::intra_dc_math::validate_sample_type::<T>(info.bit_depth())?;
        let (mut spare, intra_prediction_scratch) = match spare {
            Some(mut spare) => {
                let scratch = core::mem::take(&mut spare.intra_prediction_scratch);
                (spare.into_plane_samples(), scratch)
            }
            None => (
                crate::FramePlaneSamples::default(),
                IntraPredictionScratch::new(),
            ),
        };
        let luma_size = info.storage_luma_size();
        let luma_rect = info.visible_luma_rect();
        let mut make = |plane, size, rect, rows| {
            CurrentFramePlane::band(plane, size, rect, rows, spare.take(plane))
        };
        let y = make(PlaneId::Y, luma_size, luma_rect, luma_rows)?;
        let chroma_rows = luma_rows.div_ceil(1 << info.pixel_format().subsampling_y());
        let (u, v) = match chroma_plane_geometry(info.pixel_format(), luma_size, luma_rect)? {
            None => (None, None),
            Some((size, rect)) => (
                Some(make(PlaneId::U, size, rect, chroma_rows)?),
                Some(make(PlaneId::V, size, rect, chroma_rows)?),
            ),
        };
        Ok(Self {
            info,
            y,
            u,
            v,
            intra_prediction_scratch,
            kernels,
        })
    }

    /// A band over full-width plane rows another owner lends: each plane's rows start at plane row `origin_y`, and the band keeps `scratch`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn lend_band(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        [y, u, v]: [Option<(crate::LentRows<T>, usize, usize)>; 3],
        scratch: IntraPredictionScratch<T>,
    ) -> Result<Self> {
        crate::intra_dc_math::validate_sample_type::<T>(info.bit_depth())?;
        let lent = |plane,
                    storage_size: PlaneSize,
                    visible_rect: PlaneRect,
                    rows: Option<(_, usize, usize)>| {
            let Some((samples, origin_y, stride)) = rows else {
                return Err(ReconError::MissingChromaPlane { plane });
            };
            let samples: crate::LentRows<T> = samples;
            let end = samples
                .len()
                .checked_div(stride)
                .and_then(|rows| origin_y.checked_add(rows));
            if samples.is_empty()
                || stride < storage_size.width()
                || !samples.len().is_multiple_of(stride)
                || end.is_none_or(|end| end > storage_size.height())
            {
                return Err(ReconError::WorkspaceRectOutOfBounds {
                    plane,
                    storage: storage_size.into(),
                    rect: visible_rect.into(),
                });
            }
            Ok(CurrentFramePlane {
                plane,
                storage_size,
                visible_rect,
                origin_y,
                stride,
                coded_origin: 0,
                border: 0,
                extend_borders: false,
                samples: super::PlaneSamples::lent(samples),
                pool: None,
            })
        };
        let luma_size = info.storage_luma_size();
        let y = lent(PlaneId::Y, luma_size, info.visible_luma_rect(), y)?;
        let (u, v) = match chroma_plane_geometry(
            info.pixel_format(),
            luma_size,
            info.visible_luma_rect(),
        )? {
            None if u.is_none() && v.is_none() => (None, None),
            None => return Err(ReconError::UnexpectedChromaPlane { plane: PlaneId::U }),
            Some((size, rect)) => (
                Some(lent(PlaneId::U, size, rect, u)?),
                Some(lent(PlaneId::V, size, rect, v)?),
            ),
        };
        Ok(Self {
            info,
            y,
            u,
            v,
            intra_prediction_scratch: scratch,
            kernels,
        })
    }

    /// The address of the first luma sample of a band `Self::lend_band` made, or `None` for a workspace that owns its samples.
    pub fn lent_luma_addr(&self) -> Option<usize> {
        self.y.samples.lent_addr()
    }
}

impl<'storage, T: ReconSample> CurrentFrameRect<'storage, T> {
    /// The rectangle over full-width plane bands `(samples, stride)` the caller holds exclusively, for a decode that selected `kernels`: each band holds exactly the plane rows of `luma_rect` or of its chroma rectangle.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn from_bands(
        info: DecodedFrameInfo,
        kernels: crate::KernelSelection,
        luma_rect: PlaneRect,
        [y, u, v]: [Option<(&'storage mut [T], usize)>; 3],
    ) -> Result<Self> {
        let luma = info.storage_luma_size();
        let chroma = chroma_region(info, luma_rect)?;
        let band =
            |plane, storage_size: PlaneSize, rect: PlaneRect, band: (&'storage mut [T], _)| {
                let (samples, stride) = band;
                let fits = rect.x() == 0
                    && rect.width() == storage_size.width()
                    && stride >= rect.width()
                    && rect.height().checked_mul(stride) == Some(samples.len());
                ensure_rect_in_storage(plane, storage_size, rect)?;
                fits.then_some(CurrentFramePlaneRect {
                    plane,
                    storage_size,
                    rect,
                    stride,
                    samples,
                })
                .ok_or(ReconError::InvalidBounds {
                    context: "current-frame rectangle surface is not a full-width band",
                })
            };
        let missing = |plane| ReconError::WorkspaceRectOutOfBounds {
            plane,
            storage: luma.into(),
            rect: luma_rect.into(),
        };
        let y = band(
            PlaneId::Y,
            luma,
            luma_rect,
            y.ok_or_else(|| missing(PlaneId::Y))?,
        )?;
        let (u, v) = match (chroma, u, v) {
            (None, None, None) => (None, None),
            (Some((size, rect)), Some(u), Some(v)) => (
                Some(band(PlaneId::U, size, rect, u)?),
                Some(band(PlaneId::V, size, rect, v)?),
            ),
            _ => return Err(missing(PlaneId::U)),
        };
        Ok(Self {
            info,
            kernels,
            y,
            u,
            v,
        })
    }
}

const BAND_EDGE_ROWS: usize = 1;

impl<T: ReconSample> CurrentFramePlane<T> {
    fn band(
        plane: PlaneId,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        rows: usize,
        mut samples: crate::PlaneBuf<T>,
    ) -> Result<Self> {
        let padded_width = storage_size
            .width()
            .checked_add(2 * crate::PLANE_BORDER)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "current-frame band width",
            })?;
        let stride = crate::plane_buf::plane_stride::<T>(padded_width).ok_or(
            ReconError::ArithmeticOverflow {
                context: "current-frame band stride",
            },
        )?;
        let len = rows
            .saturating_add(BAND_EDGE_ROWS)
            .min(storage_size.height())
            .checked_mul(stride)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "current-frame band sample count",
            })?;
        samples.truncate(len);
        samples.try_resize(len, T::default()).map_err(|_| {
            ReconError::WorkspaceAllocationFailed {
                plane,
                context: "band sample buffer",
            }
        })?;
        Ok(Self {
            plane,
            storage_size,
            visible_rect,
            origin_y: 0,
            stride,
            coded_origin: 0,
            border: 0,
            extend_borders: false,
            samples: super::PlaneSamples::owned(samples),
            pool: None,
        })
    }

    /// The first plane row this plane stores.
    pub const fn origin_y(&self) -> usize {
        self.origin_y
    }

    /// Plane rows `start..end`, which must all be stored.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn rows(&self, start: usize, end: usize) -> Result<&[T]> {
        let (stride, rows) = (self.stride_samples(), end.saturating_sub(start));
        let local = self.band_row(start, rows)?;
        Ok(&self.samples[local * stride..(local + rows) * stride])
    }
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// Runs `write` over the exclusive destination rows of one block rectangle as a `PlaneMut`.
    #[inline]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn with_rect_block_rows_mut<R, E>(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        write: impl FnOnce(&mut PlaneMut<'_, T>) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E>
    where
        E: From<ReconError>,
    {
        let rect = block_rect(x, y, size)?;
        let target = self.plane_mut(plane)?;
        if target.clamp_rect_to_storage(rect)? != rect {
            return Ok(None);
        }
        let stride = target.stride_samples();
        let local_y = target.band_row(rect.y(), rect.height())?;
        let (samples, stride) =
            super::contiguous_span(&mut target.samples, stride, rect.x(), local_y, rect)?;
        let local_rect = PlaneRect::new_unchecked(0, 0, rect.width(), rect.height());
        let mut view = PlaneMut::from_parts(samples, stride, rect.size(), local_rect);
        write(&mut view).map(Some)
    }
}

/// One block lying wholly inside plane storage, with the stored samples around it: an intra predictor reads its § 7.13.2 edges straight from the frame and writes its prediction in place.
pub struct IntraBlockFrame<'a, T: ReconSample> {
    samples: &'a mut [T],
    origin: usize,
    row_start: usize,
    stride: usize,
    above_len: usize,
    rows_below: usize,
}

impl<T: ReconSample> IntraBlockFrame<'_, T> {
    /// The stored row above the block from its first column, up to the plane's right storage edge; empty in the plane's first row.
    #[inline]
    pub fn above_row(&self) -> &[T] {
        match self.origin.checked_sub(self.stride) {
            Some(start) if self.above_len > 0 => self
                .samples
                .get(start..start + self.above_len)
                .unwrap_or_default(),
            _ => &[],
        }
    }

    /// Copies the column left of the block from its first row into `out`, up to the plane's bottom storage edge, and returns how many samples it copied: none in the plane's first column.
    #[inline]
    pub fn left_column(&self, out: &mut [T]) -> usize {
        let stride = self.stride.max(1);
        let rows = self.samples.get(self.row_start..).unwrap_or_default();
        let len = out.len().min(self.rows_below).min(rows.len() / stride);
        let column = (self.origin - self.row_start).wrapping_sub(1);
        if column >= stride {
            return 0;
        }
        for (slot, row) in out[..len].iter_mut().zip(rows.chunks_exact(stride)) {
            *slot = row[column];
        }
        len
    }

    /// Plane rows from the block's first row down to the bottom storage edge, stored or not.
    #[inline]
    pub const fn left_extent(&self) -> usize {
        self.rows_below
    }

    /// The sample above and left of the block, when both edges are stored.
    #[inline]
    pub fn top_left(&self) -> Option<T> {
        if self.above_len == 0 || self.origin == self.row_start {
            return None;
        }
        self.samples.get(self.origin - self.stride - 1).copied()
    }

    /// `Self::above_row` beside `Self::target`, for a prediction that reads its above edge straight from the frame while it writes.
    #[inline]
    pub fn above_row_and_target(&mut self) -> (&[T], &mut [T], usize) {
        let (before, target) = self
            .samples
            .split_at_mut_checked(self.origin)
            .unwrap_or_default();
        let above = match self.origin.checked_sub(self.stride) {
            Some(start) if self.above_len > 0 => before
                .get(start..start + self.above_len)
                .unwrap_or_default(),
            _ => &[],
        };
        (above, target, self.stride)
    }

    /// The block's first sample onwards and the row stride, for the prediction write.
    #[inline]
    pub fn target(&mut self) -> (&mut [T], usize) {
        (
            self.samples.get_mut(self.origin..).unwrap_or_default(),
            self.stride,
        )
    }

    fn dc_block(
        &self,
        size: IntraRectBlockSize,
        bit_depth: BitDepth,
        [left, above]: [bool; 2],
        ibp: bool,
    ) -> crate::intra_ibp_dc::DcFrameBlock {
        let rows = self.samples.len().saturating_sub(self.row_start) / self.stride.max(1);
        crate::intra_ibp_dc::DcFrameBlock {
            size,
            bit_depth,
            origin: self.origin,
            stride: self.stride,
            left: left
                && self.origin != self.row_start
                && self.rows_below.min(rows) >= size.height(),
            above: above && self.above_len >= size.width(),
            ibp,
        }
    }

    /// Predicts an AV2 § 7.13.2.10 DC or IBP-DC block in place using caller-selected `backend`.
    #[inline]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn predict_dc_with(
        &mut self,
        backend: SimdBackend,
        size: IntraRectBlockSize,
        bit_depth: BitDepth,
        edges: [bool; 2],
        ibp: bool,
    ) -> Result<()> {
        let block = self.dc_block(size, bit_depth, edges, ibp);
        crate::intra_ibp_dc::predict_dc_in_frame_with(backend, self.samples, block)
    }
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// Runs `predict` over one block and the stored samples around it.
    #[inline]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn with_intra_block_frame<R, E>(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        predict: impl FnOnce(&mut IntraBlockFrame<'_, T>) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E>
    where
        E: From<ReconError>,
    {
        match IntraBlockFrame::of(self.plane_mut(plane)?, x, y, size)? {
            Some(mut frame) => predict(&mut frame).map(Some),
            None => Ok(None),
        }
    }

    /// `Self::with_intra_block_frame` over the U and V blocks at the same position at once.
    #[inline]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn with_intra_chroma_frames<R, E>(
        &mut self,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        predict: impl FnOnce(&mut [IntraBlockFrame<'_, T>; 2]) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E>
    where
        E: From<ReconError>,
    {
        let (Some(u), Some(v)) = (self.u.as_mut(), self.v.as_mut()) else {
            return Err(ReconError::MissingChromaPlane { plane: PlaneId::U }.into());
        };
        match (
            IntraBlockFrame::of(u, x, y, size)?,
            IntraBlockFrame::of(v, x, y, size)?,
        ) {
            (Some(u), Some(v)) => predict(&mut [u, v]).map(Some),
            _ => Ok(None),
        }
    }
}

impl<'a, T: ReconSample> IntraBlockFrame<'a, T> {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn of(
        target: &'a mut CurrentFramePlane<T>,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
    ) -> Result<Option<Self>> {
        let storage = target.storage_size;
        let (width, height) = (size.width(), size.height());
        if x + width > storage.width() || y + height > storage.height() {
            return Ok(None);
        }
        let stride = target.stride_samples();
        let local_y = target.band_row(y, height)?;
        if y > 0 && local_y == 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            origin: local_y * stride + x,
            row_start: local_y * stride,
            stride,
            above_len: if y > 0 { storage.width() - x } else { 0 },
            rows_below: storage.height() - y,
            samples: &mut target.samples,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intra_ibp_dc_oracle::spec_dc;
    use crate::reconstruct::reconstruct_add_residual_with;
    use crate::{DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize};

    fn ws<T: ReconSample>(bd: BitDepth, w: usize, h: usize, fill: T) -> CurrentFrameWorkspace<T> {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bd,
            PixelFormat::Monochrome,
            PlaneSize::new(w, h).unwrap(),
            PlaneRect::new(0, 0, w, h).unwrap(),
        )
        .unwrap();
        CurrentFrameWorkspace::new(info, fill).unwrap()
    }
    fn blk(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn rejected_inputs_leave_the_plane_unchanged() {
        let (b, sz) = (crate::test_backend(), blk(2, 2));
        let mut w = ws::<u16>(BitDepth::Ten, 16, 16, 5);
        let add = |w: &mut CurrentFrameWorkspace<u16>, x, y, s, p: &[u16], r: &[i32]| {
            w.with_rect_block_rows_mut(PlaneId::Y, x, y, s, |rows| {
                rows.add_block_residual_with(b, BitDepth::Ten, p, r)
            })
        };
        assert!(matches!(
            add(&mut w, 20, 20, sz, &[0; 16], &[1; 16]),
            Err(ReconError::WorkspaceRectOutOfBounds { .. })
        ));
        assert!(matches!(
            add(&mut w, 4, 4, sz, &[0; 8], &[1; 8]),
            Err(ReconError::BufferLengthMismatch {
                expected: 16,
                actual: 8
            })
        ));
        assert!(matches!(
            add(&mut w, 4, 4, sz, &[2000; 16], &[1; 16]),
            Err(ReconError::SampleValueUnsupportedStorage {
                sample_type: "prediction",
                value: 2000,
                max: 1023
            })
        ));
        assert!(
            add(&mut w, 12, 12, blk(3, 3), &[0; 64], &[100; 64])
                .unwrap()
                .is_none()
        );
        assert!(
            w.plane(PlaneId::Y)
                .unwrap()
                .samples()
                .iter()
                .all(|&s| s == 5)
        );
        assert_eq!(
            w.with_rect_block_rows_mut(PlaneId::Y, 4, 4, blk(3, 2), |r| Ok::<_, ReconError>(
                r.visible_size()
            ))
            .unwrap(),
            Some(PlaneSize::new(8, 4).unwrap())
        );
    }

    #[test]
    fn write_through_and_intra_block_frame_match_spec() {
        fn check_wt<T: ReconSample + core::fmt::Debug + PartialEq>(
            bd: BitDepth,
            sz: IntraRectBlockSize,
            pred: &[T],
            res: &[i32],
        ) {
            let b = crate::test_backend();
            let (fw, fh) = (64 + sz.width(), 128 + sz.height());
            let mut exp = vec![T::default(); pred.len()];
            reconstruct_add_residual_with(b, pred, res, bd, &mut exp).unwrap();
            let (mut want, mut got) = (ws(bd, fw, fh, T::default()), ws(bd, fw, fh, T::default()));
            want.write_rect_block_with(b, PlaneId::Y, 64, 128, sz, &exp)
                .unwrap();
            got.with_rect_block_rows_mut(PlaneId::Y, 64, 128, sz, |r| {
                r.add_block_residual_with(b, bd, pred, res)
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                got.plane(PlaneId::Y).unwrap().samples(),
                want.plane(PlaneId::Y).unwrap().samples()
            );
        }
        fn check_dc<T: ReconSample>(bd: BitDepth, st: &mut u64) {
            let span = u64::from(bd.max_sample()) + 1;
            let mut w = ws(bd, 72, 72, T::default());
            for i in 0..72 * 72 {
                let sample = T::try_from_u16((crate::lcg_next(st) % span) as u16).unwrap();
                w.set_reconstructed_sample(PlaneId::Y, i % 72, i / 72, sample)
                    .unwrap();
            }
            for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 3), (5, 5), (6, 6)] {
                let sz = blk(lw, lh);
                for (x, y) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                    for edges in [[false, false], [true, false], [false, true], [true, true]] {
                        for ibp in [false, true] {
                            let stored = w.intra_dc_edges_for_rect(PlaneId::Y, x, y, sz).unwrap();
                            let dc_edges = crate::IntraDcEdges::new(
                                stored.left_samples().filter(|_| edges[0]),
                                stored.above_samples().filter(|_| edges[1]),
                            );
                            let pred = spec_dc(bd, sz, dc_edges, ibp);
                            w.with_intra_block_frame(PlaneId::Y, x, y, sz, |f| {
                                f.predict_dc_with(crate::test_backend(), sz, bd, edges, ibp)
                            })
                            .unwrap()
                            .unwrap();
                            for (i, &want) in pred.iter().enumerate() {
                                assert_eq!(
                                    w.reconstructed_sample(
                                        PlaneId::Y,
                                        x + i % sz.width(),
                                        y + i / sz.width()
                                    )
                                    .unwrap()
                                    .to_u16(),
                                    want
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut st = 0x2f6e_2b1c_9d4a_1357u64;
        for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 5), (5, 5), (6, 4), (6, 6)] {
            let sz = blk(lw, lh);
            let n = sz.sample_count();
            let res: Vec<i32> = (0..n)
                .map(|i| {
                    [i32::MAX, i32::MIN]
                        .get(i % 8)
                        .copied()
                        .unwrap_or((crate::lcg_next(&mut st) as i32) - (1 << 20))
                })
                .collect();
            let wide: Vec<u16> = (0..n)
                .map(|i| match i % 4 {
                    0 => 0,
                    1 => 1023,
                    2 => 1023 * u16::from(i & 4 != 0),
                    _ => (crate::lcg_next(&mut st) % 1024) as u16,
                })
                .collect();
            let narrow: Vec<u8> = wide.iter().map(|&s| s as u8).collect();
            check_wt(BitDepth::Ten, sz, &wide, &res);
            check_wt(BitDepth::Eight, sz, &narrow, &res);
        }
        check_dc::<u8>(BitDepth::Eight, &mut st);
        check_dc::<u16>(BitDepth::Ten, &mut st);
    }
}
