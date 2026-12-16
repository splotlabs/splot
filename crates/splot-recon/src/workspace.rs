// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Mutable current-frame reconstruction workspace.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::error::{bounds_err, len_err, oob, ovf};
use crate::intra_dc_math::validate_sample_type;
use crate::plane_buf::PlaneSamples;
use crate::{
    DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, FrameRef, IntraRectBlockSize,
    KernelSelection, PixelFormat, Plane, PlaneBuf, PlaneId, PlaneMut, PlanePool, PlaneRect,
    PlaneRefRows, PlaneSize, PlaneSlice, ReconError, ReconSample, Result,
};
use core::{mem, ops::Range};
use splot_core::simd::SimdBackend;
use std::sync::Arc;

mod owned_rect;
#[path = "workspace_edges.rs"]
mod workspace_edges;
#[path = "workspace_interintra.rs"]
mod workspace_interintra;
#[path = "workspace_intra_dc.rs"]
mod workspace_intra_dc;
#[path = "workspace_rows.rs"]
mod workspace_rows;
pub use owned_rect::OwnedFrameRect;
pub use workspace_edges::CurrentFrameIntraEdges;
pub use workspace_interintra::{
    InterIntraMode, wedge_mask_into_with, wedge_mask_rows, wedge_mask_unit,
};
pub use workspace_rows::IntraBlockFrame;

/// Raw mutable padded plane backing parts: `(backing, backing_len, coded_origin, stride, size, border)`.
pub type PaddedPlaneMut<T> = (core::ptr::NonNull<T>, usize, usize, usize, PlaneSize, u16);

const MAX_INTRA_PREDICTION_SAMPLES: usize = 64 * 64;

#[inline]
fn copy_u16_narrow_simd<S: fearless_simd::Simd>(simd: S, target: &mut [u8], samples: &[u16]) {
    use fearless_simd::{prelude::*, u16x8};
    let (chunks, tail) = target.as_chunks_mut::<16>();
    let (sources, src_tail) = samples.as_chunks::<16>();
    let narrow = |lanes: &[u16; 16]| {
        let (lo, hi) = lanes.split_at(8);
        u16x8::from_slice(simd, lo)
            .narrow(u16x8::from_slice(simd, hi))
            .to_array()
    };
    for (dst, src) in chunks.iter_mut().zip(sources) {
        *dst = narrow(src);
    }
    if !tail.is_empty() {
        let mut padded = [0; 16];
        padded[..tail.len()].copy_from_slice(src_tail); // splot-copy-ok: zero-padded last chunk of a narrowed row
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
    kernels: KernelSelection,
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
    crate::pub_getters! {
        "Creates empty reusable prediction buffers." const fn new() -> Self => Self { buffers: [Vec::new(), Vec::new()] };
        "Creates two reusable prediction buffers with equal initial capacity."
        #[must_use] fn with_capacity(cap: usize) -> Self => Self { buffers: core::array::from_fn(|_| Vec::with_capacity(cap)) };
        "Returns a prediction buffer to this scratch owner for reuse."
        fn recycle_buffer(&mut self, slot: IntraPredictionScratchBuffer, buf: Vec<T>) => *self.buffer_mut(slot) = buf;
        "Takes one prediction buffer of `sample_count` samples from this scratch owner."
        fn take_buffer(&mut self, slot: IntraPredictionScratchBuffer, plane: PlaneId, count: usize) -> Result<Vec<T>> => {
            if count > MAX_INTRA_PREDICTION_SAMPLES { return Err(bounds_err("intra prediction scratch exceeds max block")); }
            let mut buf = mem::take(self.buffer_mut(slot));
            if buf.capacity() < count { buf.try_reserve_exact(count - buf.len()).map_err(|_| ReconError::WorkspaceAllocationFailed { plane, context: "intra prediction scratch" })?; }
            buf.resize(count, T::default());
            Ok(buf)
        };
    }
    fn buffer_mut(&mut self, slot: IntraPredictionScratchBuffer) -> &mut Vec<T> {
        &mut self.buffers[usize::from(slot == IntraPredictionScratchBuffer::Secondary)]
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

#[inline]
fn slice_rect_rows<T: ReconSample>(
    s: &[T],
    st: usize,
    sz: PlaneSize,
    (ox, oy): (usize, usize),
    r: PlaneRect,
) -> Result<PlaneRefRows<'_, T>> {
    let local = PlaneRect::new(r.x() - ox, r.y() - oy, r.width(), r.height())?;
    Ok(PlaneSlice::from_parts(s, st, sz, local).visible_rows())
}

#[inline]
fn contiguous_span<T>(
    samples: &mut [T],
    st: usize,
    lx: usize,
    ly: usize,
    r: PlaneRect,
) -> Result<(&mut [T], usize)> {
    let (base, end) = ly
        .checked_mul(st)
        .and_then(|s| s.checked_add(lx))
        .and_then(|b| {
            Some((
                b,
                b.checked_add((r.height() - 1).checked_mul(st)?)?
                    .checked_add(r.width())?,
            ))
        })
        .ok_or(ovf("contiguous target span"))?;
    let avail = samples.len();
    Ok((samples.get_mut(base..end).ok_or(len_err(end, avail))?, st))
}

fn ensure_surface_rect(band: PlaneRect, rect: PlaneRect) -> Result<()> {
    if rect_is_within(rect, band) {
        Ok(())
    } else {
        Err(bounds_err("workspace row band rectangle"))
    }
}

/// Exclusive Y/U/V storage for one rectangular current-frame region.
#[derive(Debug)]
pub struct CurrentFrameRect<'a, T: ReconSample> {
    info: DecodedFrameInfo,
    kernels: KernelSelection,
    y: CurrentFramePlaneRect<'a, T>,
    u: Option<CurrentFramePlaneRect<'a, T>>,
    v: Option<CurrentFramePlaneRect<'a, T>>,
}
impl<'storage, T: ReconSample> CurrentFrameRect<'storage, T> {
    crate::pub_getters! {
        "Returns the decoded-frame metadata for this rectangle." const fn info(&self) -> DecodedFrameInfo => self.info;
        "Returns the luma rectangle in global plane coordinates." const fn luma_rect(&self) -> PlaneRect => self.y.rect;
    }
    fn plane(&self, pl: PlaneId) -> Result<&CurrentFramePlaneRect<'storage, T>> {
        select_plane(pl, &self.y, self.u.as_ref(), self.v.as_ref())
    }
    fn plane_mut(&mut self, pl: PlaneId) -> Result<&mut CurrentFramePlaneRect<'storage, T>> {
        select_plane(pl, &mut self.y, self.u.as_mut(), self.v.as_mut())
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
impl<T: ReconSample> CurrentFrameSurface<'_, '_, T> {
    crate::pub_getters! {
        "Returns the decoded-frame metadata for this target."
        fn info(&self) -> DecodedFrameInfo => match self { Self::Frame(w) => w.info(), Self::Rect(r) => r.info(), Self::OwnedRect(r) => r.info() };
        "The kernels of the decode this target reconstructs for."
        fn kernels(&self) -> KernelSelection => match self { Self::Frame(w) => w.kernels(), Self::Rect(r) => r.kernels, Self::OwnedRect(r) => r.kernels() };
        "Returns the complete frame-plane storage size."
        fn plane_storage_size(&self, plane: PlaneId) -> Result<PlaneSize> => match self { Self::Frame(w) => Ok(w.plane(plane)?.storage_size()), Self::Rect(r) => Ok(r.plane(plane)?.storage_size), Self::OwnedRect(r) => r.plane_storage_size(plane) };
        "Iterates over a checked target-local rectangle using global coordinates."
        fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> => match self {
            Self::Frame(w) => w.rect_rows(plane, rect),
            Self::Rect(s) => { let pl = s.plane(plane)?; ensure_rect_in_storage(pl.plane, pl.storage_size, rect)?; ensure_surface_rect(pl.rect, rect)?; slice_rect_rows(pl.samples, pl.stride, pl.storage_size, (0, pl.rect.y()), rect) }
            Self::OwnedRect(s) => s.rect_rows(plane, rect),
        };
        "Writes row-strided samples into a checked target rectangle using caller-selected `backend`."
        fn write_rect_with(&mut self, be: SimdBackend, pl: PlaneId, rc: PlaneRect, src: &[T], src_st: usize) -> Result<()> => {
            let max = self.info().bit_depth().max_sample();
            let (dst, dst_st, local, rc) = self.resolve_clipped_target_mut(pl, rc)?;
            validate_write_source_with(be, pl, rc, src, src_st, dst_st, max)?;
            copy_into_rect(dst, dst_st, local, rc, (src, src_st), copy_row_samples)
        };
        "The target `Self::with_contiguous_rect_mut` runs on, or `None` if clipped or invalid."
        fn rect_mut(&mut self, pl: PlaneId, rc: PlaneRect) -> Option<(&mut [T], usize)> => if let Self::Frame(w) = self { w.plane_mut(pl).ok()?.rect_mut(rc) } else { self.contiguous_rect(pl, rc).ok()? };
        "Writes one contiguous rectangular prediction block using caller-selected `backend`."
        fn write_rect_block_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, s: &[T]) -> Result<()> => self.write_rect_with(be, pl, checked_sample_block_rect(x, y, sz, s.len())?, s, sz.width());
        "Writes row-strided `u16` prediction samples directly into this surface using `backend`."
        fn write_u16_rect_with(&mut self, be: SimdBackend, pl: PlaneId, rc: PlaneRect, src: &[u16], src_st: usize) -> Result<()> => {
            let max = self.info().bit_depth().max_sample();
            let (dst, st, local, rc) = self.resolve_clipped_target_mut(pl, rc)?;
            validate_strided_source_len(rc, src.len(), src_st)?;
            if crate::sample_range::u16_samples_exceed_with(be, src, max) {
                for (sample_index, &value) in src.iter().enumerate() {
                    T::try_from_u16(value)?;
                    if value > max { return Err(ReconError::SampleOutOfRange { plane: pl, sample_index, value, max }); }
                }
            }
            copy_into_rect(dst, st, local, rc, (src, src_st), |dst_row, src_row| copy_u16_samples(be, dst_row, src_row))
        };
        "The `Self::rect_mut` targets of `rect` in both chroma planes, or `None` if either is `None`."
        fn chroma_rects_mut(&mut self, rc: PlaneRect) -> Option<[(&mut [T], usize); 2]> => {
            fn rect_span<'a, T: ReconSample>(t: &'a mut CurrentFramePlaneRect<'_, T>, rc: PlaneRect) -> Option<(&'a mut [T], usize)> {
                ensure_surface_rect(t.rect, rc).ok()?;
                contiguous_span(t.samples, t.stride, rc.x(), rc.y() - t.rect.y(), rc).ok()
            }
            let sf = match self { Self::Frame(ws) => return Some([ws.u.as_mut()?.rect_mut(rc)?, ws.v.as_mut()?.rect_mut(rc)?]), Self::OwnedRect(sf) => return sf.chroma_rects_mut(rc), Self::Rect(sf) => sf };
            if clamp_rect_to_storage(PlaneId::U, sf.plane(PlaneId::U).ok()?.storage_size, rc).ok()? != rc { return None; }
            Some([rect_span(sf.u.as_mut()?, rc)?, rect_span(sf.v.as_mut()?, rc)?])
        };
        "Adds an adjusted-size signed residual block, duplicating 64-sample transform sides per AV2 § 7.15.4."
        fn add_adjusted_residual_rect_block_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, res: &[i32]) -> Result<()> => {
            if sz.log2_width() < 6 && sz.log2_height() < 6 { return self.add_residual_rect_block_with(be, pl, x, y, sz, res); }
            let (ws, hs) = (usize::from(sz.log2_width() == 6), usize::from(sz.log2_height() == 6));
            let (aw, ah) = (sz.width() >> ws, sz.height() >> hs);
            if res.len() != aw * ah { return Err(len_err(aw * ah, res.len())); }
            self.add_residual_rows(be, pl, block_rect(x, y, sz)?, res, (aw, ws, hs))
        };
        "Adds a contiguous signed residual block directly to reconstructed samples using `backend`."
        fn add_residual_rect_block_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, res: &[i32]) -> Result<()> => self.add_residual_rows(be, pl, checked_sample_block_rect(x, y, sz, res.len())?, res, (sz.width(), 0, 0));
        "Mutable residual block slice and stride after the same checks as `add_residual_rect_block_with`, or `None` on overhang."
        fn residual_rect_mut(&mut self, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize) -> Result<Option<(&mut [T], usize)>> => {
            let rc = block_rect(x, y, sz)?;
            if let Self::Frame(w) = self { return Ok(w.plane_mut(pl)?.rect_mut(rc)); }
            let (buf, st, clipped, _) = self.residual_target(pl, rc)?;
            Ok((clipped == rc).then_some((buf, st)))
        };
        "Adds one constant signed residual directly to a rectangular block using `backend`."
        fn add_constant_residual_rect_block_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, res: i32) -> Result<()> => {
            let (buf, st, rc, max) = self.residual_target(pl, block_rect(x, y, sz)?)?;
            let geom = (0, st, rc.width(), rc.height());
            if let Some(samples) = T::u8_slice_mut(buf) { crate::reconstruct::add_constant_u8_rows_with(be, samples, geom, res); }
            else if let Some(samples) = T::u16_slice_mut(buf) { crate::reconstruct::add_constant_u16_rows_with(be, samples, geom, res, max); }
            Ok(())
        };
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn resolve_plane_target_mut(
        &mut self,
        pl: PlaneId,
        rc: PlaneRect,
    ) -> Result<(&mut [T], usize, (usize, usize))> {
        let (s, st, lx, ly) = match self {
            Self::Frame(ws) => {
                let t = ws.plane_mut(pl)?;
                let (st, ly) = (t.stride_samples(), t.band_row(rc.y(), rc.height())?);
                (&mut t.samples[..], st, rc.x(), ly)
            }
            Self::Rect(sf) => {
                let t = sf.plane_mut(pl)?;
                ensure_surface_rect(t.rect, rc)?;
                (&mut t.samples[..], t.stride, rc.x(), rc.y() - t.rect.y())
            }
            Self::OwnedRect(sf) => {
                let (reg, s) = sf.plane_region_mut(pl)?;
                ensure_surface_rect(reg.rect, rc)?;
                (
                    s,
                    reg.rect.width(),
                    rc.x() - reg.rect.x(),
                    rc.y() - reg.rect.y(),
                )
            }
        };
        Ok((s, st, (lx, ly)))
    }
    #[allow(clippy::type_complexity, clippy::inline_always)]
    #[inline(always)]
    fn resolve_clipped_target_mut(
        &mut self,
        pl: PlaneId,
        rc: PlaneRect,
    ) -> Result<(&mut [T], usize, (usize, usize), PlaneRect)> {
        let rc = clamp_rect_to_storage(pl, self.plane_storage_size(pl)?, rc)?;
        let (s, st, local) = self.resolve_plane_target_mut(pl, rc)?;
        Ok((s, st, local, rc))
    }
    /// Runs `write` over contiguous storage for one exact target rectangle, or `Ok(None)` if clipped.
    pub fn with_contiguous_rect_mut<R>(
        &mut self,
        pl: PlaneId,
        rc: PlaneRect,
        write: impl FnOnce(&mut [T], usize) -> Result<R>,
    ) -> Result<Option<R>> {
        let Some((s, st)) = self.contiguous_rect(pl, rc)? else {
            return Ok(None);
        };
        write(s, st).map(Some)
    }
    #[inline]
    fn contiguous_rect(&mut self, pl: PlaneId, rc: PlaneRect) -> Result<Option<(&mut [T], usize)>> {
        if clamp_rect_to_storage(pl, self.plane_storage_size(pl)?, rc)? != rc {
            return Ok(None);
        }
        let (s, st, (lx, ly)) = self.resolve_plane_target_mut(pl, rc)?;
        contiguous_span(s, st, lx, ly, rc).map(Some)
    }
    #[inline]
    fn residual_target(
        &mut self,
        pl: PlaneId,
        rc: PlaneRect,
    ) -> Result<(&mut [T], usize, PlaneRect, u16)> {
        let max = self.info().bit_depth().max_sample();
        let (dst, st, (lx, ly), rc) = self.resolve_clipped_target_mut(pl, rc)?;
        let (span, st) = contiguous_span(dst, st, lx, ly, rc)?;
        Ok((span, st, rc, max))
    }
    #[inline]
    fn add_residual_rows(
        &mut self,
        be: SimdBackend,
        pl: PlaneId,
        rc: PlaneRect,
        res: &[i32],
        (src_st, ws, hs): (usize, usize, usize),
    ) -> Result<()> {
        let (buf, st, rc, max) = self.residual_target(pl, rc)?;
        crate::reconstruct::add_residual_rows_in_place_with(
            be,
            buf,
            0,
            st,
            rc.width(),
            rc.height(),
            res,
            src_st,
            ws,
            hs,
            i32::from(max),
        );
        Ok(())
    }
}

pub(crate) fn chroma_region(
    info: DecodedFrameInfo,
    rc: PlaneRect,
) -> Result<Option<(PlaneSize, PlaneRect)>> {
    let (fmt, luma) = (info.pixel_format(), info.storage_luma_size());
    let Some(st) = fmt.chroma_size(luma)? else {
        return Ok(None);
    };
    let (sx, sy) = (1usize << fmt.subsampling_x(), 1usize << fmt.subsampling_y());
    let right = rc
        .x()
        .checked_add(rc.width())
        .ok_or(ovf("rectangle surface chroma right edge"))?;
    let bottom = rc
        .y()
        .checked_add(rc.height())
        .ok_or(ovf("rectangle surface chroma bottom edge"))?;
    let (cx, cy) = (rc.x() / sx, rc.y() / sy);
    if cx > st.width() || cy > st.height() {
        return Err(oob(PlaneId::Y, luma, rc));
    }
    let chroma = PlaneRect::new(
        cx,
        cy,
        right.div_ceil(sx).min(st.width()) - cx,
        bottom.div_ceil(sy).min(st.height()) - cy,
    )?;
    Ok(Some((st, chroma)))
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    pub(super) fn build_planes(
        info: DecodedFrameInfo,
        kernels: KernelSelection,
        scratch: IntraPredictionScratch<T>,
        reject_mono_chroma: bool,
        mut make: impl FnMut(PlaneId, PlaneSize, PlaneRect) -> Result<CurrentFramePlane<T>>,
    ) -> Result<Self> {
        validate_sample_type::<T>(info.bit_depth())?;
        let (ls, lr) = (info.storage_luma_size(), info.visible_luma_rect());
        let y = make(PlaneId::Y, ls, lr)?;
        let (u, v) = match chroma_plane_geometry(info.pixel_format(), ls, lr)? {
            None if reject_mono_chroma => {
                return Err(ReconError::UnexpectedChromaPlane { plane: PlaneId::U });
            }
            None => (None, None),
            Some((sz, rc)) => (
                Some(make(PlaneId::U, sz, rc)?),
                Some(make(PlaneId::V, sz, rc)?),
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
    pub(super) fn with_planes(
        info: DecodedFrameInfo,
        kernels: KernelSelection,
        fill: Option<T>,
        rec: &mut FramePlaneSamples<T>,
        extend: bool,
    ) -> Result<Self> {
        let pool = rec.pool.clone();
        Self::build_planes(
            info,
            kernels,
            IntraPredictionScratch::new(),
            false,
            |pl, sz, rc| {
                CurrentFramePlane::new(pl, sz, rc, fill, rec.take(pl), pool.as_ref(), extend)
            },
        )
    }
    crate::pub_getters! {
        "Creates a workspace from decoded-frame metadata and an initial fill."
        fn new(info: DecodedFrameInfo, fill: T) -> Result<Self> => { check_sample(PlaneId::Y, 0, fill, info.bit_depth().max_sample())?; Self::with_planes(info, KernelSelection::default(), Some(fill), &mut FramePlaneSamples::default(), true) };
        "The kernels the decoder of this frame selected." #[must_use] fn kernels(&self) -> KernelSelection => self.kernels;
        "Returns the decoded-frame metadata used to construct the workspace." const fn info(&self) -> DecodedFrameInfo => self.info;
        "Returns an immutable workspace plane by identifier." fn plane(&self, plane: PlaneId) -> Result<&CurrentFramePlane<T>> => select_plane(plane, &self.y, self.u.as_ref(), self.v.as_ref());
        "Borrows the workspace as an immutable `FrameRef` without copying."
        fn as_frame_ref(&self) -> Result<FrameRef<'_, T>> => { let (y, u, v) = map_planes(&self.y, self.u.as_ref(), self.v.as_ref(), CurrentFramePlane::as_plane_ref)?; Ok(FrameRef::from_parts(self.info, y, u, v)) };
        "Borrows all present planes mutably as disjoint `PlaneMut` views without copying."
        fn planes_mut(&mut self) -> Result<[Option<PlaneMut<'_, T>>; 3]> => { let (y, u, v) = map_planes(&mut self.y, self.u.as_mut(), self.v.as_mut(), |pl| { pl.ensure_whole_plane()?; Ok(PlaneMut::from_parts(&mut pl.samples, pl.stride, pl.storage_size, pl.visible_rect)) })?; Ok([Some(y), u, v]) };
        "Hands this workspace's sample buffers to the next frame that needs them."
        #[must_use] fn into_plane_samples(mut self) -> FramePlaneSamples<T> => FramePlaneSamples::new(self.y.samples.take(), self.u.as_mut().map(|p| p.samples.take()), self.v.as_mut().map(|p| p.samples.take()));
        "Returns all backing samples for `plane`, including padding if present."
        fn samples(&self, plane: PlaneId) -> Result<&[T]> => { let pl = self.plane(plane)?; pl.band_row(0, pl.storage_size.height())?; Ok(pl.samples()) };
        "Returns the single already-reconstructed sample at `(x, y)` in `plane`."
        fn reconstructed_sample(&self, plane: PlaneId, x: usize, y: usize) -> Result<T> => self.plane(plane)?.reconstructed_sample(x, y);
        "Iterates over a checked rectangular region in `plane`." fn rect_rows(&self, plane: PlaneId, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> => self.plane(plane)?.rect_rows(rect);
        "Writes a single already-reconstructed sample at `(x, y)` in `plane`." fn set_reconstructed_sample(&mut self, pl: PlaneId, x: usize, y: usize, val: T) -> Result<()> => self.fill_rect(pl, PlaneRect::new(x, y, 1, 1)?, val);
        "Fills a checked rectangular region in `plane` with `sample`."
        fn fill_rect(&mut self, pl: PlaneId, rc: PlaneRect, sample: T) -> Result<()> => {
            let max = self.info.bit_depth().max_sample();
            let t = self.plane_mut(pl)?;
            check_sample(pl, 0, sample, max)?;
            let rc = t.clamp_rect_to_storage(rc)?;
            for row in rc.y()..rc.y() + rc.height() { let r = t.row_range(row, rc.x(), rc.width())?; t.samples[r].fill(sample); }
            Ok(())
        };
        "Writes a checked rectangular region in `plane` from row-strided samples using `backend`."
        fn write_rect_with(&mut self, be: SimdBackend, pl: PlaneId, rc: PlaneRect, s: &[T], st: usize) -> Result<()> => CurrentFrameSurface::Frame(self).write_rect_with(be, pl, rc, s, st);
        "Writes a contiguous rectangular prediction block into `plane` using `backend`."
        fn write_rect_block_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, s: &[T]) -> Result<()> => CurrentFrameSurface::Frame(self).write_rect_block_with(be, pl, x, y, sz, s);
        "Takes a reusable, initialized intra-prediction buffer from this workspace."
        fn take_intra_prediction_buffer(&mut self, slot: IntraPredictionScratchBuffer, pl: PlaneId, count: usize) -> Result<Vec<T>> => self.intra_prediction_scratch.take_buffer(slot, pl, count);
        "Returns an intra-prediction buffer to its reusable workspace slot."
        fn recycle_intra_prediction_buffer(&mut self, slot: IntraPredictionScratchBuffer, buf: Vec<T>) => self.intra_prediction_scratch.recycle_buffer(slot, buf);
        "Exchanges reusable intra-prediction storage with a reconstruction task."
        fn swap_intra_prediction_scratch(&mut self, scratch: &mut IntraPredictionScratch<T>) => mem::swap(&mut self.intra_prediction_scratch, scratch);
        "Freezes the workspace into an immutable decoded frame." fn freeze(mut self) -> Result<DecodedFrame<T>> => self.freeze_planes(true, false);
        "`Self::freeze` without the sample-range scan, for a decoder workspace." fn freeze_in_place_clamped(&mut self) -> Result<DecodedFrame<T>> => self.freeze_planes(false, false);
        "`Self::freeze_in_place_clamped` when `preextended` already populated padded borders." fn freeze_in_place_clamped_with_borders(&mut self, preextended: bool) -> Result<DecodedFrame<T>> => self.freeze_planes(false, preextended);
        "Borrows each present plane's raw padded backing parts for disjoint stripe publication."
        fn padded_planes_mut(&mut self) -> Result<[Option<PaddedPlaneMut<T>>; 3]> => {
            let (y, u, v) = map_planes(&mut self.y, self.u.as_mut(), self.v.as_mut(), |pl| {
                pl.ensure_whole_plane()?;
                let border = if pl.extend_borders { pl.border } else { 0 };
                let (lead, coded_len) = (pl.lead(), pl.storage_size.height() * pl.stride);
                let origin = pl.coded_origin - lead;
                let (raw, len) = pl.samples.backing_mut_for_publication(lead, origin, coded_len);
                Ok((raw, len, origin, pl.stride, pl.storage_size, border))
            })?;
            Ok([Some(y), u, v])
        };
    }

    /// Copies an already reconstructed source rectangle within one workspace plane in place.
    pub fn copy_rect_within_plane(
        &mut self,
        plane: PlaneId,
        source: PlaneRect,
        target: PlaneRect,
    ) -> Result<()> {
        let pl = self.plane_mut(plane)?;
        pl.ensure_rect(source)?;
        pl.ensure_rect(target)?;
        if source.size() != target.size() {
            return Err(bounds_err(
                "workspace copy source and target shape mismatch",
            ));
        }
        let (src_y, dst_y) = (
            pl.band_row(source.y(), source.height())?,
            pl.band_row(target.y(), target.height())?,
        );
        let (stride, wid, hgt) = (pl.stride_samples(), source.width(), source.height());
        let samples = &mut pl.samples;
        if src_y + hgt <= dst_y || dst_y + hgt <= src_y {
            let (low, high) = samples.split_at_mut(src_y.max(dst_y) * stride);
            let (src_buf, src_base, dst_buf, dst_base) = if src_y < dst_y {
                (&*low, src_y * stride + source.x(), high, target.x())
            } else {
                (&*high, source.x(), low, dst_y * stride + target.x())
            };
            copy_disjoint_rect(
                &src_buf[src_base..],
                stride,
                &mut dst_buf[dst_base..],
                stride,
                wid,
                hgt,
            );
            return Ok(());
        }
        let rev = target.y() >= source.y();
        for idx in 0..hgt {
            let row = if rev { hgt - 1 - idx } else { idx };
            let (src_s, dst_s) = (
                (src_y + row) * stride + source.x(),
                (dst_y + row) * stride + target.x(),
            );
            if src_s + wid <= dst_s {
                let (head, tail) = samples.split_at_mut(dst_s);
                copy_row_samples(&mut tail[..wid], &head[src_s..src_s + wid]);
            } else if dst_s + wid <= src_s {
                let (head, tail) = samples.split_at_mut(src_s);
                copy_row_samples(&mut head[dst_s..dst_s + wid], &tail[..wid]);
            } else {
                // splot-copy-ok: in-place overlap-safe IntrABC block copy
                samples.copy_within(src_s..src_s + wid, dst_s);
            }
        }
        Ok(())
    }

    fn freeze_planes(&mut self, scan: bool, preextended: bool) -> Result<DecodedFrame<T>> {
        for pl in [Some(&mut self.y), self.u.as_mut(), self.v.as_mut()]
            .into_iter()
            .flatten()
        {
            Plane::<T>::check_padded_buf(
                pl.storage_size,
                pl.stride,
                pl.visible_rect,
                pl.coded_origin,
                pl.border,
                pl.samples.backing_len(),
            )?;
            if pl.extend_borders && !preextended && pl.border > 0 {
                let (st, lead, bnd) = (pl.stride, pl.lead(), pl.border.into());
                let (wid, hgt) = (pl.storage_size.width(), pl.storage_size.height());
                pl.samples
                    .with_backing_mut(pl.coded_origin, hgt * st, |bak| {
                        let rows = &mut bak[lead..];
                        crate::extend_plane_borders_slice(rows, 0, st, wid, hgt, bnd, 0, hgt);
                    });
            }
        }
        let take = |pl: &mut CurrentFramePlane<T>| {
            let bnd = if pl.extend_borders { pl.border } else { 0 };
            Plane::from_padded_checked_buf(
                pl.storage_size,
                pl.stride,
                pl.visible_rect,
                pl.coded_origin,
                bnd,
                pl.samples.take(),
            )
        };
        let planes = FramePlanes::new(
            take(&mut self.y),
            self.u.as_mut().map(take),
            self.v.as_mut().map(take),
        );
        if let Err(err) = DecodedFrame::validate(self.info, &planes, scan) {
            let (py, pu, pv) = planes.into_parts();
            for (pl, fr) in [
                (Some(&mut self.y), Some(py)),
                (self.u.as_mut(), pu),
                (self.v.as_mut(), pv),
            ] {
                if let (Some(pl), Some(fr)) = (pl, fr) {
                    pl.samples = PlaneSamples::owned_coded(
                        fr.into_samples(),
                        pl.coded_origin,
                        pl.storage_size.height() * pl.stride,
                    );
                }
            }
            return Err(err);
        }
        #[cfg(any(debug_assertions, fuzzing))]
        assert!(
            scan || DecodedFrame::validate(self.info, &planes, true).is_ok(),
            "a decoder writer stored a sample above the bit depth"
        );
        Ok(DecodedFrame::from_validated(self.info, planes))
    }

    fn plane_mut(&mut self, plane: PlaneId) -> Result<&mut CurrentFramePlane<T>> {
        select_plane(plane, &mut self.y, self.u.as_mut(), self.v.as_mut())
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
    samples: PlaneSamples<T>,
    pool: Option<Arc<PlanePool>>,
}
impl<T: ReconSample> Drop for CurrentFramePlane<T> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(self.samples.take());
        }
    }
}
impl<T: ReconSample> CurrentFramePlane<T> {
    /// Returns the count of unused samples before the padded rows.
    const fn lead(&self) -> usize {
        self.coded_origin - self.border as usize * (self.stride + 1)
    }
    #[inline]
    fn rect_mut(&mut self, rc: PlaneRect) -> Option<(&mut [T], usize)> {
        let (st, sz, ly) = (
            self.stride,
            self.storage_size,
            rc.y().checked_sub(self.origin_y)?,
        );
        if rc.x().saturating_add(rc.width()) > sz.width()
            || rc.y().saturating_add(rc.height()) > sz.height()
        {
            return None;
        }
        let len = (rc.height() - 1) * st + rc.width();
        Some((
            self.samples.get_mut(ly * st + rc.x()..)?.get_mut(..len)?,
            st,
        ))
    }
    fn new(
        plane: PlaneId,
        storage_size: PlaneSize,
        visible_rect: PlaneRect,
        fill: Option<T>,
        mut samples: PlaneBuf<T>,
        pool: Option<&Arc<PlanePool>>,
        extend_borders: bool,
    ) -> Result<Self> {
        visible_rect
            .ensure_within(storage_size)
            .map_err(|_| oob(plane, storage_size, visible_rect))?;
        let border = crate::PLANE_BORDER;
        let (stride, req, coded_origin) = Plane::<T>::padded_layout(storage_size, border)?;
        if let Some(pool) = pool
            && samples.capacity() < req
        {
            pool.recycle(mem::take(&mut samples));
            samples = pool.take(req);
        }
        samples.truncate(req);
        let recycled = samples.len();
        samples
            .try_resize(req, fill.unwrap_or_default())
            .map_err(|_| ReconError::WorkspaceAllocationFailed {
                plane,
                context: "sample buffer",
            })?;
        if let Some(fill) = fill {
            samples[..recycled.min(req)].fill(fill);
        }
        samples[..coded_origin - border * (stride + 1)].fill(T::default());
        let coded_len = storage_size.height() * stride;
        Ok(Self {
            pool: pool.map(Arc::clone),
            plane,
            storage_size,
            visible_rect,
            origin_y: 0,
            stride,
            coded_origin,
            border: border as u16,
            extend_borders,
            samples: PlaneSamples::owned_coded(samples, coded_origin, coded_len),
        })
    }
    crate::pub_getters! {
        "Returns the plane identifier." const fn plane_id(&self) -> PlaneId => self.plane;
        "Returns the full storage dimensions in samples." const fn storage_size(&self) -> PlaneSize => self.storage_size;
        "Returns the storage stride in samples." const fn stride_samples(&self) -> usize => self.stride;
        "Returns the visible decoded-output rectangle." const fn visible_rect(&self) -> PlaneRect => self.visible_rect;
        "Returns the required backing sample count." fn required_samples(&self) -> usize => self.samples.backing_len();
        "Returns the backing allocation size in bytes for the sample type." fn allocation_bytes(&self) -> usize => self.samples.backing_len() * mem::size_of::<T>();
        "Returns all coded samples for this plane, from row `Self::origin_y` down." fn samples(&self) -> &[T] => &self.samples;
        "Returns the already-reconstructed sample at `(x, y)` in this plane."
        fn reconstructed_sample(&self, x: usize, y: usize) -> Result<T> => { if x >= self.storage_size.width() || y >= self.storage_size.height() { return Err(oob(self.plane, self.storage_size, PlaneRect::new(x, y, 1, 1)?)); } Ok(self.samples[self.sample_index(x, y)?]) };
        "Borrows this plane's storage as an immutable `PlaneSlice` without copying."
        fn as_plane_ref(&self) -> Result<PlaneSlice<'_, T>> => { self.ensure_whole_plane()?; Ok(PlaneSlice::from_parts(&self.samples, self.stride, self.storage_size, self.visible_rect)) };
        "Iterates over a checked rectangular region in this plane."
        fn rect_rows(&self, rect: PlaneRect) -> Result<PlaneRefRows<'_, T>> => { self.ensure_rect(rect)?; slice_rect_rows(&self.samples, self.stride, self.storage_size, (0, self.origin_y), rect) };
    }
    fn ensure_whole_plane(&self) -> Result<()> {
        if self.origin_y == 0 && self.samples.len() >= self.stride * self.storage_size.height() {
            return Ok(());
        }
        Err(oob(
            self.plane,
            self.storage_size,
            PlaneRect::new(0, 0, self.stride, self.storage_size.height())?,
        ))
    }
    fn clamp_rect_to_storage(&self, rc: PlaneRect) -> Result<PlaneRect> {
        clamp_rect_to_storage(self.plane, self.storage_size, rc)
    }
    fn ensure_rect(&self, rc: PlaneRect) -> Result<()> {
        ensure_rect_in_storage(self.plane, self.storage_size, rc)?;
        self.band_row(rc.y(), rc.height()).map(|_| ())
    }
    #[inline]
    fn band_row(&self, y: usize, rows: usize) -> Result<usize> {
        let (st, in_pl) = (
            self.stride.max(1),
            y.saturating_add(rows) <= self.storage_size.height(),
        );
        match y.checked_sub(self.origin_y) {
            Some(loc)
                if in_pl && loc.saturating_add(rows).saturating_mul(st) <= self.samples.len() =>
            {
                Ok(loc)
            }
            _ => Err(oob(
                self.plane,
                self.storage_size,
                PlaneRect::new(0, y, self.storage_size.width(), rows.max(1))?,
            )),
        }
    }
    #[inline]
    fn sample_index(&self, x: usize, y: usize) -> Result<usize> {
        let idx = self
            .band_row(y, 1)?
            .checked_mul(self.stride)
            .ok_or(ovf("current-frame workspace row offset"))?
            .checked_add(x)
            .ok_or(ovf("current-frame workspace sample index"))?;
        if idx < self.samples.len() {
            Ok(idx)
        } else {
            Err(oob(
                self.plane,
                self.storage_size,
                PlaneRect::new(x, y, 1, 1)?,
            ))
        }
    }
    fn row_range(&self, row: usize, x: usize, wid: usize) -> Result<Range<usize>> {
        let start = self.sample_index(x, row)?;
        let end = start
            .checked_add(wid)
            .ok_or(ovf("current-frame workspace row range"))?;
        if end <= self.samples.len() {
            Ok(start..end)
        } else {
            Err(oob(
                self.plane,
                self.storage_size,
                PlaneRect::new(x, row, wid, 1)?,
            ))
        }
    }
}

fn check_sample<T: ReconSample>(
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
    fmt: PixelFormat,
    coded: PlaneSize,
    vis: PlaneRect,
) -> Result<Option<(PlaneSize, PlaneRect)>> {
    let (Some(sto), Some(vsz)) = (fmt.chroma_size(coded)?, fmt.chroma_size(vis.size())?) else {
        return Ok(None);
    };
    Ok(Some((
        sto,
        PlaneRect::new(
            vis.x() >> fmt.subsampling_x(),
            vis.y() >> fmt.subsampling_y(),
            vsz.width(),
            vsz.height(),
        )?,
    )))
}
fn checked_sample_block_rect(
    x: usize,
    y: usize,
    sz: IntraRectBlockSize,
    actual: usize,
) -> Result<PlaneRect> {
    if actual != sz.sample_count() {
        return Err(len_err(sz.sample_count(), actual));
    }
    block_rect(x, y, sz)
}
fn block_rect(x: usize, y: usize, sz: IntraRectBlockSize) -> Result<PlaneRect> {
    PlaneRect::new(x, y, sz.width(), sz.height())
}
#[inline]
fn select_plane<P>(plane: PlaneId, y: P, u: Option<P>, v: Option<P>) -> Result<P> {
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
fn clamp_rect_to_storage(pl: PlaneId, st: PlaneSize, rc: PlaneRect) -> Result<PlaneRect> {
    if rc.x() >= st.width() || rc.y() >= st.height() {
        return Err(oob(pl, st, rc));
    }
    let (w, h) = (
        rc.width().min(st.width() - rc.x()),
        rc.height().min(st.height() - rc.y()),
    );
    if w == rc.width() && h == rc.height() {
        Ok(rc)
    } else {
        PlaneRect::new(rc.x(), rc.y(), w, h)
    }
}
fn ensure_rect_in_storage(pl: PlaneId, st: PlaneSize, rc: PlaneRect) -> Result<()> {
    if rc.is_within(st) {
        Ok(())
    } else {
        Err(oob(pl, st, rc))
    }
}
fn rect_is_within(rc: PlaneRect, b: PlaneRect) -> bool {
    let (Some(ox), Some(oy)) = (rc.x().checked_sub(b.x()), rc.y().checked_sub(b.y())) else {
        return false;
    };
    ox.checked_add(rc.width()).is_some_and(|r| r <= b.width())
        && oy
            .checked_add(rc.height())
            .is_some_and(|bt| bt <= b.height())
}

#[inline]
fn copy_into_rect<T, S>(
    target: &mut [T],
    st: usize,
    (lx, ly): (usize, usize),
    rc: PlaneRect,
    (src, src_st): (&[S], usize),
    mut copy_row: impl FnMut(&mut [T], &[S]),
) -> Result<()> {
    let (dst, _) = contiguous_span(target, st, lx, ly, rc)?;
    for row in 0..rc.height() {
        let (s, d) = (row * src_st, row * st);
        copy_row(&mut dst[d..d + rc.width()], &src[s..s + rc.width()]);
    }
    Ok(())
}

#[allow(clippy::inline_always)]
#[inline(always)]
fn copy_disjoint_rect<T: ReconSample>(
    src: &[T],
    src_st: usize,
    dst: &mut [T],
    dst_st: usize,
    wid: usize,
    hgt: usize,
) {
    macro_rules! fixed {
        ($n:literal) => {
            for row in 0..hgt {
                let (s, d) = (row * src_st, row * dst_st);
                // splot-copy-ok: dispatch once per rectangle so row copies have a constant size.
                dst[d..d + $n].copy_from_slice(&src[s..s + $n]);
            }
        };
    }
    match wid {
        2 => fixed!(2),
        4 => fixed!(4),
        8 => fixed!(8),
        16 => fixed!(16),
        32 => fixed!(32),
        64 => fixed!(64),
        128 => fixed!(128),
        256 => fixed!(256),
        _ => {
            for row in 0..hgt {
                let (s, d) = (row * src_st, row * dst_st);
                copy_row_samples(&mut dst[d..d + wid], &src[s..s + wid]);
            }
        }
    }
}

fn copy_row_samples<T: ReconSample>(dst: &mut [T], src: &[T]) {
    macro_rules! step {
        ($done:ident, $len:ident, $dst:ident, $src:ident; $($n:literal),+) => { $(if $done + $n <= $len { copy_fixed_chunk::<$n, T>($dst, $src, $done); $done += $n; })+ };
    }
    debug_assert_eq!(dst.len(), src.len(), "rect row copy length mismatch");
    let len = dst.len();
    if mem::size_of_val(dst) >= 512 {
        // splot-copy-ok: full-width rows take the tuned library memcpy past the crossover.
        dst[..len].copy_from_slice(&src[..len]);
        return;
    }
    let mut done = 0;
    step!(done, len, dst, src; 256, 128, 64, 32, 16, 8, 4, 2);
    if done < len {
        dst[done] = src[done];
    }
}
#[inline]
fn copy_fixed_chunk<const N: usize, T: ReconSample>(dst: &mut [T], src: &[T], at: usize) {
    // splot-copy-ok: a fixed chunk length folds into inline vector loads and stores.
    dst[at..at + N].copy_from_slice(&src[at..at + N]);
}
fn copy_u16_samples<T: ReconSample>(be: SimdBackend, dst: &mut [T], src: &[u16]) {
    if let Some(d) = T::u16_slice_mut(dst) {
        copy_row_samples(d, src);
    } else if let Some(d) = T::u8_slice_mut(dst) {
        let len = d.len().min(src.len());
        splot_core::with_simd!(be, simd => copy_u16_narrow_simd(simd, &mut d[..len], &src[..len]));
    }
}

fn validate_strided_source_len(rc: PlaneRect, len: usize, st: usize) -> Result<()> {
    if st < rc.width() {
        return Err(ReconError::StrideTooSmall {
            stride_samples: st,
            storage_width: rc.width(),
        });
    }
    let exp = rc
        .height()
        .checked_sub(1)
        .ok_or(ReconError::ZeroDimension {
            field: "workspace rectangle height",
        })?
        .checked_mul(st)
        .ok_or(ovf("current-frame workspace source row span"))?
        .checked_add(rc.width())
        .ok_or(ovf("current-frame workspace source sample span"))?;
    if len < exp {
        return Err(len_err(exp, len));
    }
    Ok(())
}

fn validate_write_source_with<T: ReconSample>(
    be: SimdBackend,
    pl: PlaneId,
    rc: PlaneRect,
    src: &[T],
    src_st: usize,
    dst_st: usize,
    max: u16,
) -> Result<()> {
    validate_strided_source_len(rc, src.len(), src_st)?;
    let base0 = rc
        .y()
        .checked_mul(dst_st)
        .and_then(|s| s.checked_add(rc.x()))
        .ok_or(ovf("current-frame workspace global target row offset"))?;
    if src_st == rc.width()
        && let Some(span) = rc.width().checked_mul(rc.height())
        && let Some(s) = src.get(..span)
        && !crate::sample_range::samples_exceed_with(be, s, max)
    {
        return Ok(());
    }
    for row in 0..rc.height() {
        let srow = &src[row * src_st..row * src_st + rc.width()];
        if crate::sample_range::samples_exceed_with(be, srow, max) {
            let base = base0 + row * dst_st;
            for (col, &s) in srow.iter().enumerate() {
                check_sample(pl, base + col, s, max)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod workspace_tests;
