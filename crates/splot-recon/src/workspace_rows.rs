// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Write-through mutable row access to one current-frame block rectangle.

use super::{
    CurrentFramePlane, CurrentFramePlaneRect, CurrentFrameRect, CurrentFrameWorkspace,
    IntraPredictionScratch, block_rect, chroma_region, ensure_rect_in_storage,
};
use crate::error::{bounds_err, oob, ovf};
use crate::{
    BitDepth, DecodedFrameInfo, FramePlaneSamples, IntraRectBlockSize, KernelSelection, LentRows,
    PlaneBuf, PlaneId, PlaneMut, PlaneRect, PlaneSize, ReconError, ReconSample, Result,
};
use splot_core::simd::SimdBackend;

const BAND_EDGE_ROWS: usize = 1;

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    crate::pub_getters! {
        "Creates a workspace over recycled plane storage without initializing samples."
        fn new_recycled(info: DecodedFrameInfo, kernels: KernelSelection) -> Result<Self> => Self::with_planes(info, kernels, None, &mut FramePlaneSamples::default(), true);
        "Creates a workspace over retired plane buffers with explicit border-extension policy."
        fn new_recycled_for_frame(info: DecodedFrameInfo, kernels: KernelSelection, rec: &mut FramePlaneSamples<T>, extend: bool) -> Result<Self> => Self::with_planes(info, kernels, None, rec, extend);
        "Creates a band storing `luma_rows` superblock rows plus one above edge row, from row 0."
        fn new_band(info: DecodedFrameInfo, kernels: KernelSelection, luma_rows: usize, spare: Option<Self>) -> Result<Self> => {
            let (mut spare, scratch) = match spare {
                Some(mut sp) => { let sc = core::mem::take(&mut sp.intra_prediction_scratch); (sp.into_plane_samples(), sc) }
                None => (FramePlaneSamples::default(), IntraPredictionScratch::new()),
            };
            let chroma_rows = luma_rows.div_ceil(1 << info.pixel_format().subsampling_y());
            Self::build_planes(info, kernels, scratch, false, |pl, sz, rc| CurrentFramePlane::band(pl, sz, rc, if pl == PlaneId::Y { luma_rows } else { chroma_rows }, spare.take(pl)))
        };
        "Creates a band over caller-lent full-width plane rows starting at `origin_y`, keeping `scratch`."
        fn lend_band(info: DecodedFrameInfo, kernels: KernelSelection, mut lent_planes: [Option<(LentRows<T>, usize, usize)>; 3], scratch: IntraPredictionScratch<T>) -> Result<Self> => {
            let has_chroma = lent_planes[1].is_some() || lent_planes[2].is_some();
            Self::build_planes(info, kernels, scratch, has_chroma, |plane, storage_size, visible_rect| {
                let Some((samples, origin_y, stride)) = lent_planes[plane.index()].take() else { return Err(ReconError::MissingChromaPlane { plane }); };
                let end = samples.len().checked_div(stride).and_then(|rows| origin_y.checked_add(rows));
                if samples.is_empty() || stride < storage_size.width() || !samples.len().is_multiple_of(stride) || end.is_none_or(|end_row| end_row > storage_size.height()) { return Err(oob(plane, storage_size, visible_rect)); }
                Ok(CurrentFramePlane { plane, storage_size, visible_rect, origin_y, stride, coded_origin: 0, border: 0, extend_borders: false, samples: super::PlaneSamples::lent(samples), pool: None })
            })
        };
        "Address of the first luma sample of a lent band, or `None` for an owned workspace."
        fn lent_luma_addr(&self) -> Option<usize> => self.y.samples.lent_addr();
    }
    /// Runs `write` over the exclusive destination rows of one block rectangle as a `PlaneMut`.
    #[inline]
    pub fn with_rect_block_rows_mut<R, E: From<ReconError>>(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        write: impl FnOnce(&mut PlaneMut<'_, T>) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E> {
        let rc = block_rect(x, y, size)?;
        let target = self.plane_mut(plane)?;
        if target.clamp_rect_to_storage(rc)? != rc {
            return Ok(None);
        }
        let (st, ly) = (
            target.stride_samples(),
            target.band_row(rc.y(), rc.height())?,
        );
        let (samples, st) = super::contiguous_span(&mut target.samples, st, rc.x(), ly, rc)?;
        let mut view = PlaneMut::from_parts(
            samples,
            st,
            rc.size(),
            PlaneRect::new_unchecked(0, 0, rc.width(), rc.height()),
        );
        write(&mut view).map(Some)
    }
    /// Runs `predict` over one block and the stored samples around it.
    #[inline]
    pub fn with_intra_block_frame<R, E: From<ReconError>>(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        predict: impl FnOnce(&mut IntraBlockFrame<'_, T>) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E> {
        match IntraBlockFrame::of(self.plane_mut(plane)?, x, y, size)? {
            Some(mut frame) => predict(&mut frame).map(Some),
            None => Ok(None),
        }
    }
    /// `Self::with_intra_block_frame` over the U and V blocks at the same position at once.
    #[inline]
    pub fn with_intra_chroma_frames<R, E: From<ReconError>>(
        &mut self,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        predict: impl FnOnce(&mut [IntraBlockFrame<'_, T>; 2]) -> core::result::Result<R, E>,
    ) -> core::result::Result<Option<R>, E> {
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

impl<'storage, T: ReconSample> CurrentFrameRect<'storage, T> {
    crate::pub_getters! {
        "Builds a rectangle over caller-held full-width plane bands `(samples, stride)`."
        fn from_bands(info: DecodedFrameInfo, kernels: KernelSelection, luma_rect: PlaneRect, [y, u, v]: [Option<(&'storage mut [T], usize)>; 3]) -> Result<Self> => {
            let (luma, chroma) = (info.storage_luma_size(), chroma_region(info, luma_rect)?);
            let band = |plane, storage_size: PlaneSize, rect: PlaneRect, (samples, stride): (&'storage mut [T], usize)| {
                ensure_rect_in_storage(plane, storage_size, rect)?;
                let fits = rect.x() == 0 && rect.width() == storage_size.width() && stride >= rect.width() && rect.height().checked_mul(stride) == Some(samples.len());
                fits.then_some(CurrentFramePlaneRect { plane, storage_size, rect, stride, samples }).ok_or(bounds_err("current-frame rectangle surface is not a full-width band"))
            };
            let y = band(PlaneId::Y, luma, luma_rect, y.ok_or_else(|| oob(PlaneId::Y, luma, luma_rect))?)?;
            let (u, v) = match (chroma, u, v) { (None, None, None) => (None, None), (Some((sz, rc)), Some(u), Some(v)) => (Some(band(PlaneId::U, sz, rc, u)?), Some(band(PlaneId::V, sz, rc, v)?)), _ => return Err(oob(PlaneId::U, luma, luma_rect)) };
            Ok(Self { info, kernels, y, u, v })
        };
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn band(
        plane: PlaneId,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        rows: usize,
        mut samples: PlaneBuf<T>,
    ) -> Result<Self> {
        let padded = storage_size
            .width()
            .checked_add(2 * crate::PLANE_BORDER)
            .ok_or(ovf("current-frame band width"))?;
        let stride =
            crate::plane_buf::plane_stride::<T>(padded).ok_or(ovf("current-frame band stride"))?;
        let len = rows
            .saturating_add(BAND_EDGE_ROWS)
            .min(storage_size.height())
            .checked_mul(stride)
            .ok_or(ovf("current-frame band sample count"))?;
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
    crate::pub_getters! {
        "The first plane row this plane stores." const fn origin_y(&self) -> usize => self.origin_y;
        "Plane rows `start..end`, which must all be stored."
        fn rows(&self, start: usize, end: usize) -> Result<&[T]> => { let (st, n) = (self.stride_samples(), end.saturating_sub(start)); let l = self.band_row(start, n)?; Ok(&self.samples[l * st..(l + n) * st]) };
    }
}

/// One block wholly inside plane storage with surrounding stored samples for in-place intra prediction.
pub struct IntraBlockFrame<'a, T: ReconSample> {
    samples: &'a mut [T],
    origin: usize,
    row_start: usize,
    stride: usize,
    above_len: usize,
    rows_below: usize,
}
impl<'a, T: ReconSample> IntraBlockFrame<'a, T> {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn of(
        target: &'a mut CurrentFramePlane<T>,
        x: usize,
        y: usize,
        sz: IntraRectBlockSize,
    ) -> Result<Option<Self>> {
        let (st_sz, wid, hgt) = (target.storage_size, sz.width(), sz.height());
        if x + wid > st_sz.width() || y + hgt > st_sz.height() {
            return Ok(None);
        }
        let (st, ly) = (target.stride_samples(), target.band_row(y, hgt)?);
        if y > 0 && ly == 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            origin: ly * st + x,
            row_start: ly * st,
            stride: st,
            above_len: if y > 0 { st_sz.width() - x } else { 0 },
            rows_below: st_sz.height() - y,
            samples: &mut target.samples,
        }))
    }
    #[inline]
    fn above_from(buf: &[T], orig: usize, st: usize, len: usize) -> &[T] {
        match orig.checked_sub(st) {
            Some(s) if len > 0 => buf.get(s..s + len).unwrap_or_default(),
            _ => &[],
        }
    }
    crate::pub_getters! {
        "Stored row above the block up to the right storage edge; empty on row 0."
        fn above_row(&self) -> &[T] => Self::above_from(self.samples, self.origin, self.stride, self.above_len);
        "Plane rows from the block's first row down to the bottom storage edge." const fn left_extent(&self) -> usize => self.rows_below;
        "Sample above and left of the block when both edges are stored."
        fn top_left(&self) -> Option<T> => (self.above_len != 0 && self.origin != self.row_start).then(|| self.samples.get(self.origin - self.stride - 1).copied()).flatten();
        "`Self::above_row` beside `Self::target`, for predictions reading above while writing."
        fn above_row_and_target(&mut self) -> (&[T], &mut [T], usize) => { let (bef, tgt) = self.samples.split_at_mut_checked(self.origin).unwrap_or_default(); (Self::above_from(bef, self.origin, self.stride, self.above_len), tgt, self.stride) };
        "The block's first sample onwards and the row stride, for the prediction write."
        fn target(&mut self) -> (&mut [T], usize) => (self.samples.get_mut(self.origin..).unwrap_or_default(), self.stride);
        "Predicts an AV2 § 7.13.2.10 DC or IBP-DC block in place using caller-selected `backend`."
        fn predict_dc_with(&mut self, be: SimdBackend, size: IntraRectBlockSize, bit_depth: BitDepth, [left, above]: [bool; 2], ibp: bool) -> Result<()> => {
            let rows = self.samples.len().saturating_sub(self.row_start) / self.stride.max(1);
            crate::intra_ibp_dc::predict_dc_in_frame_with(be, self.samples, crate::intra_ibp_dc::DcFrameBlock {
                size, bit_depth, origin: self.origin, stride: self.stride,
                left: left && self.origin != self.row_start && self.rows_below.min(rows) >= size.height(),
                above: above && self.above_len >= size.width(), ibp,
            })
        };
        "Copies the column left of the block into `out`, returning the sample count copied."
        fn left_column(&self, out: &mut [T]) -> usize => {
            let (st, rows) = (self.stride.max(1), self.samples.get(self.row_start..).unwrap_or_default());
            let (len, col) = (out.len().min(self.rows_below).min(rows.len() / st), (self.origin - self.row_start).wrapping_sub(1));
            if col >= st { return 0; }
            for (slot, row) in out[..len].iter_mut().zip(rows.chunks_exact(st)) { *slot = row[col]; }
            len
        };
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
        let (be, sz) = (crate::test_backend(), blk(2, 2));
        let mut w = ws::<u16>(BitDepth::Ten, 16, 16, 5);
        let add = |w: &mut CurrentFrameWorkspace<u16>, x, y, s, p: &[u16], r: &[i32]| {
            w.with_rect_block_rows_mut(PlaneId::Y, x, y, s, |rows| {
                rows.add_block_residual_with(be, BitDepth::Ten, p, r)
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
            let (be, fw, fh) = (crate::test_backend(), 64 + sz.width(), 128 + sz.height());
            let mut exp = vec![T::default(); pred.len()];
            reconstruct_add_residual_with(be, pred, res, bd, &mut exp).unwrap();
            let (mut want, mut got) = (ws(bd, fw, fh, T::default()), ws(bd, fw, fh, T::default()));
            want.write_rect_block_with(be, PlaneId::Y, 64, 128, sz, &exp)
                .unwrap();
            got.with_rect_block_rows_mut(PlaneId::Y, 64, 128, sz, |r| {
                r.add_block_residual_with(be, bd, pred, res)
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                got.plane(PlaneId::Y).unwrap().samples(),
                want.plane(PlaneId::Y).unwrap().samples()
            );
        }
        fn check_dc<T: ReconSample>(bd: BitDepth, st: &mut u64) {
            let (span, mut w) = (u64::from(bd.max_sample()) + 1, ws(bd, 72, 72, T::default()));
            for i in 0..72 * 72 {
                w.set_reconstructed_sample(
                    PlaneId::Y,
                    i % 72,
                    i / 72,
                    T::try_from_u16((crate::lcg_next(st) % span) as u16).unwrap(),
                )
                .unwrap();
            }
            for (lw, lh) in [(2, 2), (2, 4), (3, 3), (4, 3), (5, 5), (6, 6)] {
                let sz = blk(lw, lh);
                for (x, y) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                    for edges in [[false, false], [true, false], [false, true], [true, true]] {
                        for ibp in [false, true] {
                            let stored = w.intra_dc_edges_for_rect(PlaneId::Y, x, y, sz).unwrap();
                            let pred = spec_dc(
                                bd,
                                sz,
                                crate::IntraDcEdges::new(
                                    stored.left_samples().filter(|_| edges[0]),
                                    stored.above_samples().filter(|_| edges[1]),
                                ),
                                ibp,
                            );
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
            let (sz, n) = (blk(lw, lh), blk(lw, lh).sample_count());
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
            check_wt(BitDepth::Ten, sz, &wide, &res);
            check_wt(
                BitDepth::Eight,
                sz,
                &wide.iter().map(|&s| s as u8).collect::<Vec<_>>(),
                &res,
            );
        }
        check_dc::<u8>(BitDepth::Eight, &mut st);
        check_dc::<u16>(BitDepth::Ten, &mut st);
    }
}
