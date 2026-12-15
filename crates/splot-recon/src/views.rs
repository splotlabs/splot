// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical borrowed plane and frame views (`PlaneSlice`, `PlaneMut`, `FrameRef`).
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::error::{len_err, ovf, sat_u32};
use crate::frame::validate_frame_planes;
use crate::{
    BitDepth, DecodedFrameInfo, Plane, PlaneId, PlaneRect, PlaneSize, ReconError, ReconSample,
    Result,
};
use splot_core::simd::SimdBackend;

const ORIGIN_MASK: u32 = 0x00ff_ffff;

fn validate_plane_view(len: usize, stride: usize, vis: PlaneRect) -> Result<PlaneSize> {
    let row_end = vis
        .x()
        .checked_add(vis.width())
        .ok_or(ovf("plane view visible row end"))?;
    if stride < row_end {
        return Err(ReconError::StrideTooSmall {
            stride_samples: stride,
            storage_width: row_end,
        });
    }
    let bottom = vis
        .y()
        .checked_add(vis.height())
        .ok_or(ovf("plane view bottom row"))?;
    let req = (bottom - 1)
        .checked_mul(stride)
        .and_then(|l| l.checked_add(row_end))
        .ok_or(ovf("plane view required length"))?;
    if req > len {
        return Err(len_err(req, len));
    }
    PlaneSize::new(row_end, bottom)
}

#[inline]
const fn pack_origin_border(origin: usize, border: u16) -> u32 {
    if origin <= ORIGIN_MASK as usize {
        let b = if border > u8::MAX as u16 {
            u8::MAX as u32
        } else {
            border as u32
        };
        (b << 24) | (origin as u32)
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug)]
struct PlaneViewLayout {
    stride_samples: u32,
    width: u32,
    height: u32,
    visible_x: u32,
    visible_y: u32,
    visible_width: u32,
    visible_height: u32,
}
impl PlaneViewLayout {
    #[inline]
    const fn new(stride: usize, st: PlaneSize, vis: PlaneRect) -> Self {
        Self {
            stride_samples: sat_u32(stride),
            width: sat_u32(st.width()),
            height: sat_u32(st.height()),
            visible_x: sat_u32(vis.x()),
            visible_y: sat_u32(vis.y()),
            visible_width: sat_u32(vis.width()),
            visible_height: sat_u32(vis.height()),
        }
    }
}

macro_rules! plane_view_layout_getters {
    () => {
        crate::pub_getters! {
            "Returns the storage stride in samples." const fn stride_samples(&self) -> usize => self.layout.stride_samples as usize;
            "Returns the coded storage dimensions in samples." const fn storage_size(&self) -> PlaneSize => PlaneSize::new_unchecked(self.layout.width as usize, self.layout.height as usize);
            "Returns the visible rectangle in coded coordinates." const fn visible_rect(&self) -> PlaneRect => PlaneRect::new_unchecked(self.layout.visible_x as usize, self.layout.visible_y as usize, self.layout.visible_width as usize, self.layout.visible_height as usize);
            "Returns the visible size." const fn visible_size(&self) -> PlaneSize => PlaneSize::new_unchecked(self.layout.visible_width as usize, self.layout.visible_height as usize);
        }
    };
}

/// Canonical immutable view over a decoded or reference plane, with optional padded borders and readable-row prefix.
#[derive(Clone, Copy, Debug)]
pub struct PlaneSlice<'a, T: ReconSample = u16> {
    samples: &'a [T],
    backing: &'a [T],
    origin_and_border: u32,
    readable_rows: u32,
    layout: PlaneViewLayout,
}
/// Backward-compatible alias for `PlaneSlice`.
pub type PlaneRef<'a, T> = PlaneSlice<'a, T>;

impl<'a, T: ReconSample> PlaneSlice<'a, T> {
    #[cfg(test)]
    #[inline]
    pub(crate) fn from_published_strided(
        s: &'a [T],
        st: usize,
        w: usize,
        h: usize,
        rh: usize,
    ) -> Result<Self> {
        Self::from_published_padded(s, 0, st, w, h, rh, 0)
    }
    #[inline]
    pub(crate) fn from_padded_parts(
        backing: &'a [T],
        origin: usize,
        stride: usize,
        st: PlaneSize,
        vis: PlaneRect,
        rh: u32,
        border: u16,
    ) -> Self {
        let samples = if origin == 0 && border == 0 {
            backing
        } else {
            let end = origin
                .saturating_add((rh as usize).saturating_mul(stride))
                .min(backing.len());
            backing.get(origin..end).unwrap_or_default()
        };
        let mut sl = Self::from_settled_parts(samples, backing, origin, stride, st, vis, border);
        sl.readable_rows = rh;
        sl
    }
    #[inline]
    pub(crate) const fn from_settled_parts(
        samples: &'a [T],
        backing: &'a [T],
        origin: usize,
        stride: usize,
        st: PlaneSize,
        vis: PlaneRect,
        border: u16,
    ) -> Self {
        let layout = PlaneViewLayout::new(stride, st, vis);
        Self {
            samples,
            backing,
            origin_and_border: pack_origin_border(origin, border),
            readable_rows: layout.height,
            layout,
        }
    }
    #[inline]
    pub(crate) const fn from_parts(s: &'a [T], st: usize, sz: PlaneSize, vis: PlaneRect) -> Self {
        Self::from_settled_parts(s, s, 0, st, sz, vis, 0)
    }
    plane_view_layout_getters!();
    crate::pub_getters! {
        "Borrows a full-geometry plane backed by an already-published padded buffer."
        fn from_published_padded(backing: &'a [T], origin: usize, stride: usize, width: usize, height: usize, readable_rows: usize, border: u16) -> Result<Self> => {
            let size = PlaneSize::new(width, height)?;
            if readable_rows == 0 || readable_rows > height { return Err(len_err(width, 0)); }
            let samples = backing.get(origin..).ok_or(len_err(origin, backing.len()))?;
            let req = (readable_rows - 1).checked_mul(stride).and_then(|p| p.checked_add(width)).ok_or(ovf("plane slice size"))?;
            if stride < width || samples.len() < req { return Err(len_err(req, samples.len())); }
            Ok(Self::from_padded_parts(backing, origin, stride, size, PlaneRect::new_unchecked(0, 0, width, height), sat_u32(readable_rows), border))
        };
        "Borrows `samples` as an immutable plane view over `visible_rect`."
        fn new(s: &'a [T], st: usize, vis: PlaneRect) -> Result<Self> => Ok(Self::from_parts(s, st, validate_plane_view(s.len(), st, vis)?, vis));
        "Borrows a contiguous row-major `width * height` sample buffer."
        fn from_contiguous(s: &'a [T], w: usize, h: usize) -> Result<Self> => { let exp = w.checked_mul(h).ok_or(ovf("plane slice size"))?; if s.len() != exp { return Err(len_err(exp, s.len())); } Self::from_strided(s, w, w, h) };
        "Borrows `height` rows of `width` samples spaced `stride` samples apart."
        fn from_strided(s: &'a [T], st: usize, w: usize, h: usize) -> Result<Self> => Self::from_published_padded(s, 0, st, w, h, h, 0);
        "Borrows every row of a settled `Plane`, or `None` for a vacant one."
        fn of_plane(p: &'a Plane<T>) -> Option<Self> => { let sz = p.storage_size(); (sz.width() != 0 && sz.height() != 0).then(|| p.as_plane_ref()) };
        "Returns the coded width in samples." const fn width(&self) -> usize => self.layout.width as usize;
        "Returns the coded height in samples." const fn height(&self) -> usize => self.layout.height as usize;
        "Returns the number of published readable rows." const fn readable_rows(&self) -> usize => self.readable_rows as usize;
        "Returns `(border_x, border_top, border_bottom)` in samples." const fn borders(&self) -> (u16, u16, u16) => { let b = (self.origin_and_border >> 24) as u16; (b, b, if self.readable_rows == self.layout.height { b } else { 0 }) };
        "Returns the sample offset of coded `(0, 0)` within the backing allocation." const fn coded_origin(&self) -> usize => (self.origin_and_border & ORIGIN_MASK) as usize;
        "Returns the sample buffer starting at coded `(0, 0)`, including row stride padding." #[allow(clippy::inline_always)] #[inline(always)] const fn samples(&self) -> &'a [T] => self.samples;
        "Iterates over visible rows, excluding stride padding."
        fn visible_rows(&self) -> PlaneRefRows<'a, T> => { let r = self.visible_rect(); let h = self.readable_rows().saturating_sub(r.y()).min(r.height()); PlaneRefRows { samples: self.samples(), stride_samples: self.stride_samples(), visible_rect: PlaneRect::new_unchecked(r.x(), r.y(), r.width(), h), next_row: 0 } };
        "Reads `refrow`, clamping to readable rows and storage width."
        fn sample(&self, row: usize, col: usize) -> i32 => i32::from(self.samples()[row.min(self.readable_rows().saturating_sub(1)) * self.stride_samples() + col.min(self.width().saturating_sub(1))].to_u16());
        "Row `row` of the view (`width()` samples), clamped like `Self::sample`."
        fn row(&self, row: usize) -> &'a [T] => { let s = row.min(self.readable_rows().saturating_sub(1)) * self.stride_samples(); &self.samples()[s..s + self.width()] };
        "Returns the `width()` samples of `row`, or `None` past the published prefix."
        #[must_use] fn readable_row(&self, row: usize) -> Option<&'a [T]> => (row < self.readable_rows()).then(|| self.samples().get(row * self.stride_samples()..)?.get(..self.width())).flatten();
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
        let (samples, stride) = (self.samples(), self.stride_samples());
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
        let st = self.stride_samples();
        Some((self.samples().get(row * st..)?, st))
    }
    #[cold]
    #[inline(never)]
    pub(crate) fn direct_padded_border_window(
        &self,
        col: i32,
        row: i32,
        cols: usize,
        rows: usize,
        reach: usize,
        [fx, fy, lx, ly]: [i32; 4],
    ) -> Option<(&'a [T], usize, usize)> {
        let (b, wid, hgt, rh) = (
            (self.origin_and_border >> 24) as i32,
            self.layout.width as i32,
            self.layout.height as i32,
            self.readable_rows as i32,
        );
        if b == 0 || rows == 0 || fx > lx || fy > ly || fx >= wid || lx < 0 || fy >= rh || ly < 0 {
            return None;
        }
        let (min_x, max_x) = (
            if fx <= 0 { -b } else { fx },
            if lx >= wid - 1 { wid + b } else { lx + 1 },
        );
        let (min_y, max_y) = (
            if fy <= 0 { -b } else { fy },
            if rh == hgt && ly >= hgt - 1 {
                hgt + b
            } else {
                ly.min(rh - 1) + 1
            },
        );
        if col < min_x || col + cols as i32 > max_x || row < min_y || row + rows as i32 > max_y {
            return None;
        }
        let st = self.stride_samples();
        let origin = usize::try_from(
            ((self.origin_and_border & ORIGIN_MASK) as isize)
                .checked_add(row as isize * st as isize)?
                .checked_add(col as isize)?,
        )
        .ok()?;
        (origin.checked_add((rows - 1) * st + reach)? <= self.backing.len()).then_some((
            self.backing,
            st,
            origin,
        ))
    }
    #[inline]
    pub(crate) fn as_u8(&self) -> Option<&PlaneSlice<'a, u8>> {
        T::planes_u8(core::array::from_ref(self))?.first()
    }
    #[inline]
    pub(crate) fn as_u16(&self) -> Option<&PlaneSlice<'a, u16>> {
        T::planes_u16(core::array::from_ref(self))?.first()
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
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.next_row >= self.visible_rect.height() {
            return None;
        }
        let s =
            (self.visible_rect.y() + self.next_row) * self.stride_samples + self.visible_rect.x();
        self.next_row += 1;
        Some(&self.samples[s..s + self.visible_rect.width()])
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.visible_rect.height() - self.next_row;
        (rem, Some(rem))
    }
}
impl<T: ReconSample> ExactSizeIterator for PlaneRefRows<'_, T> {}

/// Canonical exclusive mutable view over plane or block sample storage.
#[derive(Debug)]
pub struct PlaneMut<'a, T: ReconSample> {
    samples: &'a mut [T],
    layout: PlaneViewLayout,
}
impl<'a, T: ReconSample> PlaneMut<'a, T> {
    #[inline]
    pub(crate) const fn from_parts(
        samples: &'a mut [T],
        stride: usize,
        st: PlaneSize,
        vis: PlaneRect,
    ) -> Self {
        Self {
            samples,
            layout: PlaneViewLayout::new(stride, st, vis),
        }
    }
    plane_view_layout_getters!();
    crate::pub_getters! {
        "Borrows `samples` as an exclusive plane view." fn new(s: &'a mut [T], st: usize, vis: PlaneRect) -> Result<Self> => Ok(Self::from_parts(s, st, validate_plane_view(s.len(), st, vis)?, vis));
        "Returns the borrowed sample buffer starting at coded `(0, 0)`." const fn samples(&self) -> &[T] => self.samples;
        "Consumes the view, returning the sample slice from coded `(0, 0)` with `'a`." fn into_samples(self) -> &'a mut [T] => self.samples;
        "Returns the mutable sample buffer starting at coded `(0, 0)`." #[allow(clippy::inline_always)] #[inline(always)] fn samples_mut(&mut self) -> &mut [T] => self.samples;
        "Returns `(samples, stride)` for an in-place block predictor." #[allow(clippy::inline_always)] #[inline(always)] fn prediction_target(&mut self) -> (&mut [T], usize) => (self.samples, self.layout.stride_samples as usize);
        "Borrows this plane immutably as a `PlaneSlice`." fn as_plane_ref(&self) -> PlaneSlice<'_, T> => PlaneSlice::from_parts(self.samples, self.stride_samples(), self.storage_size(), self.visible_rect());
        "Adds `residual` to `prediction` and writes `Clip1`-clamped samples into this block target."
        fn add_block_residual_with(&mut self, be: SimdBackend, bd: BitDepth, pred: &[T], res: &[i32]) -> Result<()> => {
            let st = self.stride_samples();
            let start = (self.layout.visible_y as usize) * st + (self.layout.visible_x as usize);
            let dst = if start == 0 { &mut *self.samples } else { self.samples.get_mut(start..).unwrap_or(&mut []) };
            crate::reconstruct::add_block_residual_into_rows_with(be, pred, res, bd, dst, st, self.layout.visible_width as usize, self.layout.visible_height as usize)
        };
    }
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
    #[inline]
    pub(crate) const fn from_parts(
        info: DecodedFrameInfo,
        y: PlaneSlice<'a, T>,
        u: Option<PlaneSlice<'a, T>>,
        v: Option<PlaneSlice<'a, T>>,
    ) -> Self {
        Self { info, y, u, v }
    }
    crate::pub_getters! {
        "Builds a frame view after validating plane presence and visible geometry."
        fn new(info: DecodedFrameInfo, y: PlaneSlice<'a, T>, u: Option<PlaneSlice<'a, T>>, v: Option<PlaneSlice<'a, T>>) -> Result<Self> => { validate_frame_planes(info, [Some(y.visible_size()), u.as_ref().map(PlaneSlice::visible_size), v.as_ref().map(PlaneSlice::visible_size)], |_| Ok(()))?; Ok(Self { info, y, u, v }) };
        "Returns the decoded frame metadata." const fn info(&self) -> DecodedFrameInfo => self.info;
        "Returns the luma plane view." const fn y(&self) -> PlaneSlice<'a, T> => self.y;
        "Returns the U plane view when present." const fn u(&self) -> Option<PlaneSlice<'a, T>> => self.u;
        "Returns the V plane view when present." const fn v(&self) -> Option<PlaneSlice<'a, T>> => self.v;
        "Returns a plane view by identifier." const fn plane(&self, plane: PlaneId) -> Option<PlaneSlice<'a, T>> => match plane { PlaneId::Y => Some(self.y), PlaneId::U => self.u, PlaneId::V => self.v };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodedFrame, FramePlanes, OutputIndex, PixelFormat};

    #[test]
    fn plane_views_and_frame_ref_roundtrip_and_validate() {
        fn rows(v: PlaneSlice<'_, u8>) -> Vec<&[u8]> {
            v.visible_rows().collect()
        }
        let sz = |w, h| PlaneSize::new(w, h).unwrap();
        let rc = |x, y, w, h| PlaneRect::new(x, y, w, h).unwrap();
        let fi = |fmt| {
            DecodedFrameInfo::new(
                OutputIndex::new(0),
                BitDepth::Eight,
                fmt,
                sz(4, 4),
                rc(0, 0, 4, 4),
            )
            .unwrap()
        };
        let mut buf = [0u8, 1, 2, 3, 10, 11, 12, 13, 20, 21, 22, 23];
        let sl = PlaneSlice::new(&buf, 4, rc(1, 1, 2, 2)).unwrap();
        assert_eq!(
            (sl.visible_size(), sl.samples().as_ptr()),
            (sz(2, 2), buf.as_ptr())
        );
        assert_eq!(rows(sl), [&[11, 12][..], &[21, 22][..]]);
        assert!(matches!(
            PlaneSlice::new(&buf[..6], 2, rc(0, 0, 3, 2)),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            PlaneSlice::new(&buf[..6], 3, rc(0, 0, 3, 3)),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        let mut mv = PlaneMut::new(&mut buf, 4, rc(1, 1, 2, 2)).unwrap();
        let (raw, st) = mv.prediction_target();
        raw[st + 1..st + 3].copy_from_slice(&[0, 1]); // splot-copy-ok: test PlaneMut row write
        raw[2 * st + 1..2 * st + 3].copy_from_slice(&[10, 11]); // splot-copy-ok: test PlaneMut row write
        assert_eq!(rows(mv.as_plane_ref()), [&[0, 1][..], &[10, 11][..]]);
        mv.add_block_residual_with(
            crate::test_backend(),
            BitDepth::Eight,
            &[5, 6, 7, 8],
            &[1, 2, -2, 10],
        )
        .unwrap();
        assert_eq!(rows(mv.as_plane_ref()), [&[6, 8][..], &[5, 18][..]]);
        assert_eq!([buf[0], buf[1], buf[4], buf[8]], [0, 1, 10, 20]);
        assert_eq!(
            rows(PlaneSlice::from_published_strided(&buf[..8], 4, 4, 3, 2).unwrap()),
            [&[0, 1, 2, 3][..], &[10, 6, 8, 13][..]]
        );
        assert_eq!(
            PlaneSlice::from_published_padded(&[7u8, 8], 1, usize::MAX, 1, 1, 1, 0)
                .unwrap()
                .row(0),
            &[8]
        );
        let mk = |w, v: u8| Plane::from_vec(sz(w, w), w, rc(0, 0, w, w), vec![v; w * w]).unwrap();
        let frm = DecodedFrame::try_new(
            fi(PixelFormat::Yuv420),
            FramePlanes::new(mk(4, 7), Some(mk(2, 8)), Some(mk(2, 9))),
        )
        .unwrap();
        let fref = frm.as_frame_ref();
        assert_eq!(
            (
                fref.y().samples().as_ptr(),
                fref.u().as_ref().map(PlaneSlice::visible_size)
            ),
            (frm.y().samples().as_ptr(), Some(sz(2, 2)))
        );
        assert!(matches!(
            FrameRef::new(fi(PixelFormat::Yuv420), fref.y(), None, None),
            Err(ReconError::MissingChromaPlane { plane: PlaneId::U })
        ));
        assert!(matches!(
            FrameRef::new(fi(PixelFormat::Monochrome), fref.y(), fref.u(), None),
            Err(ReconError::UnexpectedChromaPlane { plane: PlaneId::U })
        ));
    }
}
