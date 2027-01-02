// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Write-through mutable row access to one current-frame block rectangle.

use super::{CurrentFramePlane, CurrentFrameWorkspace, block_rect};
use crate::error::{oob, ovf};
use crate::{
    BitDepth, DecodedFrameInfo, FramePlaneSamples, IntraRectBlockSize, LentRows, PlaneBuf, PlaneId,
    PlaneMut, PlaneRect, PlaneSize, ReconError, ReconSample, Result,
};
use splot_core::simd::SimdBackend;

const BAND_EDGE_ROWS: usize = 1;

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    crate::pub_getters! {
        "Creates a workspace over recycled plane storage without initializing samples."
        fn new_recycled(info: DecodedFrameInfo) -> Result<Self> => Self::with_planes(info, None, &mut FramePlaneSamples::default(), true);
        "Creates a workspace over retired plane buffers with explicit border-extension policy."
        fn new_recycled_for_frame(info: DecodedFrameInfo, rec: &mut FramePlaneSamples<T>, extend: bool) -> Result<Self> => Self::with_planes(info, None, rec, extend);
        "Creates a band storing `luma_rows` superblock rows plus one above edge row, from row 0."
        fn new_band(info: DecodedFrameInfo, luma_rows: usize, spare: Option<Self>) -> Result<Self> => {
            let mut spare = spare.map(Self::into_plane_samples).unwrap_or_default();
            let chroma_rows = luma_rows.div_ceil(1 << info.pixel_format().subsampling_y());
            Self::build_planes(info, false, |pl, sz, rc| CurrentFramePlane::band(pl, sz, rc, if pl == PlaneId::Y { luma_rows } else { chroma_rows }, spare.take(pl)))
        };
        "Creates a band over caller-lent full-width plane rows starting at `origin_y`."
        fn lend_band(info: DecodedFrameInfo, mut lent_planes: [Option<(LentRows<T>, usize, usize)>; 3]) -> Result<Self> => {
            let has_chroma = lent_planes[1].is_some() || lent_planes[2].is_some();
            Self::build_planes(info, has_chroma, |plane, storage_size, visible_rect| {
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
        samples
            .try_resize(len, T::default())
            .map_err(|_| crate::error::alloc_err(plane, "band sample buffer"))?;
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
            crate::intra_ibp_dc::predict_dc_in_frame_with(be, self.samples, crate::intra_ibp_dc::DcFrameBlock {
                size, bit_depth, origin: self.origin, stride: self.stride,
                left: left && self.origin != self.row_start && self.rows_below >= size.height()
                    && size.height() * self.stride <= self.samples.len().saturating_sub(self.row_start),
                above: above && self.above_len >= size.width(), ibp,
            })
        };
        "Copies the column left of the block into `out`, returning the sample count copied."
        fn left_column(&self, out: &mut [T]) -> usize => {
            let (st, rows) = (self.stride.max(1), self.samples.get(self.row_start..).unwrap_or_default());
            let (want, col) = (out.len().min(self.rows_below), (self.origin - self.row_start).wrapping_sub(1));
            if col >= st { return 0; }
            let len = want.min(rows.len() / st);
            let (chunks, tail) = out[..len].as_chunks_mut::<8>();
            let (groups, rem) = rows[..len * st].split_at(chunks.len() * 8 * st);
            for (dst, chunk) in chunks.iter_mut().zip(groups.chunks_exact(8 * st)) {
                let s = &chunk[col..];
                *dst = [0, 1, 2, 3, 4, 5, 6, 7].map(|k| s[k * st]);
            }
            for (slot, row) in tail.iter_mut().zip(rem.chunks_exact(st)) {
                *slot = row[col];
            }
            len
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intra_ibp_dc_oracle::spec_dc;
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
        for (x, y, samples) in [(20, 20, &[0; 16][..]), (4, 4, &[0; 8]), (4, 4, &[2000; 16])] {
            assert!(
                w.write_rect_block_with(be, PlaneId::Y, x, y, sz, samples)
                    .is_err()
            );
        }
        let write = |r: &mut PlaneMut<'_, u16>| {
            r.samples_mut().fill(9);
            Ok::<_, ReconError>(())
        };
        assert!(matches!(
            w.with_rect_block_rows_mut(PlaneId::Y, 20, 20, sz, write),
            Err(ReconError::WorkspaceRectOutOfBounds { .. })
        ));
        assert_eq!(
            w.with_rect_block_rows_mut(PlaneId::Y, 12, 12, blk(3, 3), write)
                .unwrap(),
            None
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

    fn sample_grid<T: ReconSample>(pat: u8, max: u16, st: &mut u64) -> Vec<T> {
        let span = u64::from(max) + 1;
        (0..72 * 72)
            .map(|i| {
                let s = match pat {
                    0 => 0,
                    1 => max,
                    2 => [max, 0][((i % 72) ^ (i / 72)) & 1],
                    _ => (crate::lcg_next(st) % span) as u16,
                };
                T::try_from_u16(s).unwrap()
            })
            .collect()
    }

    fn check_dc<T: ReconSample>(bd: BitDepth, st: &mut u64) {
        let (be, max) = (crate::test_backend(), bd.max_sample());
        let full = PlaneRect::new(0, 0, 72, 72).unwrap();
        let mut w = ws(bd, 72, 72, T::default());
        for pat in 0..4u8 {
            let base = sample_grid::<T>(pat, max, st);
            for sz in (2..=6).flat_map(|lw| (2..=6).map(move |lh| blk(lw, lh))) {
                for (x, y) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                    w.write_rect_with(be, PlaneId::Y, full, &base, 72).unwrap();
                    for edges in [[false, false], [true, false], [false, true], [true, true]] {
                        for ibp in [false, true] {
                            let st_e = w.intra_dc_edges_for_rect(PlaneId::Y, x, y, sz).unwrap();
                            let edge = crate::IntraDcEdges::new(
                                st_e.left_samples().filter(|_| edges[0]),
                                st_e.above_samples().filter(|_| edges[1]),
                            );
                            let pred = spec_dc(bd, sz, edge, ibp);
                            w.with_intra_block_frame(PlaneId::Y, x, y, sz, |f| {
                                f.predict_dc_with(be, sz, bd, edges, ibp)
                            })
                            .unwrap()
                            .unwrap();
                            for (i, &want) in pred.iter().enumerate() {
                                let (px, py) = (x + i % sz.width(), y + i / sz.width());
                                let got = w.reconstructed_sample(PlaneId::Y, px, py).unwrap();
                                assert_eq!(got.to_u16(), want);
                            }
                        }
                    }
                }
            }
        }
    }

    fn check_left_col<T: ReconSample>(bd: BitDepth, st: &mut u64) {
        let (be, max) = (crate::test_backend(), bd.max_sample());
        let (full, guard) = (
            PlaneRect::new(0, 0, 72, 72).unwrap(),
            T::try_from_u16(137.min(max)).unwrap(),
        );
        let mut w = ws(bd, 72, 72, T::default());
        for pat in 0..4u8 {
            let base = sample_grid::<T>(pat, max, st);
            w.write_rect_with(be, PlaneId::Y, full, &base, 72).unwrap();
            for (x, y) in [(0, 0), (1, 0), (1, 8), (8, 4), (36, 7)] {
                for req in [0usize, 1, 3, 4, 7, 8, 9, 15, 16, 17, 64, 80] {
                    let mut out = vec![guard; req + 2];
                    let got = w
                        .with_intra_block_frame(PlaneId::Y, x, y, blk(2, 2), |f| {
                            Ok::<_, ReconError>(f.left_column(&mut out[1..=req]))
                        })
                        .unwrap()
                        .unwrap();
                    assert_eq!(got, if x == 0 { 0 } else { req.min(72 - y) });
                    assert_eq!(out[0].to_u16(), guard.to_u16());
                    assert!(out[1 + got..].iter().all(|v| v.to_u16() == guard.to_u16()));
                    for (r, v) in out[1..=got].iter().enumerate() {
                        let exp = w.reconstructed_sample(PlaneId::Y, x - 1, y + r).unwrap();
                        assert_eq!(v.to_u16(), exp.to_u16());
                    }
                }
            }
        }
    }

    #[test]
    fn intra_block_frame_matches_spec() {
        let mut st = 0x2f6e_2b1c_9d4a_1357u64;
        check_dc::<u8>(BitDepth::Eight, &mut st);
        check_dc::<u16>(BitDepth::Ten, &mut st);
        check_left_col::<u8>(BitDepth::Eight, &mut st);
        check_left_col::<u16>(BitDepth::Ten, &mut st);
    }
}
