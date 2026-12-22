// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable decoded output frame model.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::intra_dc_math::validate_sample_type;
use crate::{
    BitDepth, FrameRef, OutputIndex, PixelFormat, Plane, PlaneBuf, PlaneId, PlanePool, PlaneRect,
    PlaneSize, ReconError, ReconSample, Result,
};
use splot_core::simd::SimdBackend;
use std::sync::Arc;

/// Decoded output frame metadata shared by all planes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DecodedFrameInfo {
    output_index: OutputIndex,
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
    coded_luma_size: PlaneSize,
    storage_luma_size: PlaneSize,
    visible_luma_rect: PlaneRect,
}
impl DecodedFrameInfo {
    crate::pub_getters! {
        "Creates decoded output frame metadata after validating crop geometry."
        fn new(output_index: OutputIndex, bit_depth: BitDepth, pixel_format: PixelFormat, coded_luma_size: PlaneSize, visible_luma_rect: PlaneRect) -> Result<Self> => {
            visible_luma_rect.ensure_within(coded_luma_size)?;
            validate_crop_alignment(pixel_format, visible_luma_rect)?;
            Ok(Self { output_index, bit_depth, pixel_format, coded_luma_size, storage_luma_size: coded_luma_size, visible_luma_rect })
        };
        "Sets reconstruction storage dimensions without changing the header size or crop."
        fn with_storage_luma_size(mut self, storage: PlaneSize) -> Result<Self> => { let c = self.coded_luma_size; PlaneRect::new(0, 0, c.width(), c.height())?.ensure_within(storage)?; self.storage_luma_size = storage; Ok(self) };
        "Returns the repository-owned zero-based output emission index." const fn output_index(self) -> OutputIndex => self.output_index;
        "Returns the decoded sample bit depth." const fn bit_depth(self) -> BitDepth => self.bit_depth;
        "Returns the decoded output pixel format." const fn pixel_format(self) -> PixelFormat => self.pixel_format;
        "Returns the coded luma frame size from AV2 § 6.17.4.1." const fn coded_luma_size(self) -> PlaneSize => self.coded_luma_size;
        "Returns the complete reconstruction storage size, including MI padding." const fn storage_luma_size(self) -> PlaneSize => self.storage_luma_size;
        "Returns the visible luma crop rectangle." const fn visible_luma_rect(self) -> PlaneRect => self.visible_luma_rect;
    }
}

/// Candidate planes for a decoded output frame.
#[derive(Debug, Eq, PartialEq)]
pub struct FramePlanes<T: ReconSample> {
    y: Plane<T>,
    u: Option<Plane<T>>,
    v: Option<Plane<T>>,
}
impl<T: ReconSample> FramePlanes<T> {
    pub(crate) fn into_parts(self) -> (Plane<T>, Option<Plane<T>>, Option<Plane<T>>) {
        (self.y, self.u, self.v)
    }
    crate::pub_getters! {
        "Creates a plane set for later decoded-frame validation." const fn new(y: Plane<T>, u: Option<Plane<T>>, v: Option<Plane<T>>) -> Self => Self { y, u, v };
        "Returns the Y plane." const fn y(&self) -> &Plane<T> => &self.y;
        "Returns the U plane when present." const fn u(&self) -> Option<&Plane<T>> => self.u.as_ref();
        "Returns the V plane when present." const fn v(&self) -> Option<&Plane<T>> => self.v.as_ref();
        "Returns a plane by identifier." const fn plane(&self, plane: PlaneId) -> Option<&Plane<T>> => match plane { PlaneId::Y => Some(&self.y), PlaneId::U => self.u.as_ref(), PlaneId::V => self.v.as_ref() };
    }
}

/// The sample buffers of one frame's planes, kept for the next frame's.
#[derive(Debug, Default)]
pub struct FramePlaneSamples<T: ReconSample> {
    planes: [PlaneBuf<T>; 3],
    pub(crate) pool: Option<Arc<PlanePool>>,
}
impl<T: ReconSample> FramePlaneSamples<T> {
    crate::pub_getters! {
        "Collects one frame's plane buffers, absent chroma included." #[must_use] fn new(y: PlaneBuf<T>, u: Option<PlaneBuf<T>>, v: Option<PlaneBuf<T>>) -> Self => Self { planes: [y, u.unwrap_or_default(), v.unwrap_or_default()], pool: None };
        "Names the pool this set's storage returns to." #[must_use] fn with_pool(mut self, pool: Option<&Arc<PlanePool>>) -> Self => { self.pool = pool.map(Arc::clone); self };
        "Takes the buffer kept for `plane`, leaving nothing behind." #[must_use] fn take(&mut self, plane: PlaneId) -> PlaneBuf<T> => core::mem::take(&mut self.planes[plane.index()]);
        "Returns the buffers to the pool this set names, or frees them." fn release(mut self) => { if let Some(pool) = self.pool.take() { for p in &mut self.planes { pool.recycle(core::mem::take(p)); } } };
    }
}

/// One frame's retired plane buffers, in whichever storage depth it decoded to.
#[derive(Debug, Default)]
pub enum RetiredFramePlanes {
    /// No frame has handed its buffers over yet.
    #[default]
    None,
    /// Eight-bit sample storage.
    Eight(FramePlaneSamples<u8>),
    /// Ten-bit sample storage.
    Ten(FramePlaneSamples<u16>),
}
impl RetiredFramePlanes {
    pub(crate) fn take_eight(&mut self) -> FramePlaneSamples<u8> {
        match core::mem::take(self) {
            Self::Eight(s) => s,
            _ => FramePlaneSamples::default(),
        }
    }
    pub(crate) fn take_ten(&mut self) -> FramePlaneSamples<u16> {
        match core::mem::take(self) {
            Self::Ten(s) => s,
            _ => FramePlaneSamples::default(),
        }
    }
}

pub(crate) fn validate_frame_planes(
    info: DecodedFrameInfo,
    vis: [Option<PlaneSize>; 3],
    mut on_present: impl FnMut(PlaneId) -> Result<()>,
) -> Result<()> {
    let luma = info.visible_luma_rect().size();
    let chroma = info.pixel_format().chroma_size(luma)?;
    for (plane, exp, act) in [
        (PlaneId::Y, Some(luma), vis[0]),
        (PlaneId::U, chroma, vis[1]),
        (PlaneId::V, chroma, vis[2]),
    ] {
        match (exp, act) {
            (None, Some(_)) => return Err(ReconError::UnexpectedChromaPlane { plane }),
            (Some(_), None) => return Err(ReconError::MissingChromaPlane { plane }),
            (Some(e), Some(a)) if a != e => {
                return Err(ReconError::PlaneSizeMismatch {
                    plane,
                    expected: e.into(),
                    actual: a.into(),
                });
            }
            (Some(_), Some(_)) => on_present(plane)?,
            (None, None) => {}
        }
    }
    Ok(())
}

/// Immutable decoded output frame made of owned planes.
#[derive(Debug, Eq, PartialEq)]
pub struct DecodedFrame<T: ReconSample> {
    info: DecodedFrameInfo,
    planes: FramePlanes<T>,
}
impl<T: ReconSample> DecodedFrame<T> {
    pub(crate) const fn from_validated(info: DecodedFrameInfo, planes: FramePlanes<T>) -> Self {
        Self { info, planes }
    }
    pub(crate) fn validate(
        info: DecodedFrameInfo,
        planes: &FramePlanes<T>,
        scan: Option<SimdBackend>,
    ) -> Result<()> {
        validate_sample_type::<T>(info.bit_depth)?;
        let chroma_sto = info.pixel_format.chroma_size(info.storage_luma_size)?;
        let max = info.bit_depth.max_sample();
        let vis = [
            Some(planes.y.visible_size()),
            planes.u.as_ref().map(Plane::visible_size),
            planes.v.as_ref().map(Plane::visible_size),
        ];
        validate_frame_planes(info, vis, |plane| {
            let Some(act) = planes.plane(plane) else {
                return Ok(());
            };
            if let Some(backend) = scan {
                validate_plane_samples(backend, plane, act, max)?;
            }
            #[cfg(any(debug_assertions, fuzzing))]
            assert!(
                scan.is_some() || act.samples().iter().all(|s| s.to_u16() <= max),
                "a decoder writer stored a sample above the bit depth"
            );
            let exp = if plane == PlaneId::Y {
                Some(info.storage_luma_size)
            } else {
                chroma_sto
            };
            if let Some(expected) = exp
                && expected != act.storage_size()
            {
                return Err(ReconError::PlaneStorageSizeMismatch {
                    plane,
                    expected: expected.into(),
                    actual: act.storage_size().into(),
                });
            }
            Ok(())
        })
    }
    crate::pub_getters! {
        "Creates a decoded output frame after validating AV2-derived invariants, scanning the samples using `backend`." fn try_new(backend: SimdBackend, info: DecodedFrameInfo, planes: FramePlanes<T>) -> Result<Self> => { Self::validate(info, &planes, Some(backend))?; Ok(Self { info, planes }) };
        "Hands this frame's sample buffers to the frame that replaces it." #[must_use] fn into_plane_samples(self) -> FramePlaneSamples<T> => { let FramePlanes { y, u, v } = self.planes; FramePlaneSamples::new(y.into_samples(), u.map(Plane::into_samples), v.map(Plane::into_samples)) };
        "Borrows the whole frame as an immutable `FrameRef` without copying." fn as_frame_ref(&self) -> FrameRef<'_, T> => FrameRef::from_parts(self.info, self.planes.y().as_plane_ref(), self.planes.u().map(Plane::as_plane_ref), self.planes.v().map(Plane::as_plane_ref));
        "Returns the decoded output frame metadata." const fn info(&self) -> DecodedFrameInfo => self.info;
        "Returns the repository-owned zero-based output emission index." const fn output_index(&self) -> OutputIndex => self.info.output_index;
        "Returns the decoded sample bit depth." const fn bit_depth(&self) -> BitDepth => self.info.bit_depth;
        "Returns the decoded output pixel format." const fn pixel_format(&self) -> PixelFormat => self.info.pixel_format;
        "Returns the coded luma frame size from AV2 § 6.17.4.1." const fn coded_luma_size(&self) -> PlaneSize => self.info.coded_luma_size;
        "Returns the visible luma crop rectangle." const fn visible_luma_rect(&self) -> PlaneRect => self.info.visible_luma_rect;
        "Returns the Y plane." const fn y(&self) -> &Plane<T> => &self.planes.y;
        "Returns the U plane when present." const fn u(&self) -> Option<&Plane<T>> => self.planes.u.as_ref();
        "Returns the V plane when present." const fn v(&self) -> Option<&Plane<T>> => self.planes.v.as_ref();
        "Returns a plane by identifier." const fn plane(&self, plane: PlaneId) -> Option<&Plane<T>> => self.planes.plane(plane);
    }
}

/// The emptied allocation of a retired `SharedFrame`.
#[derive(Debug)]
pub struct SharedFrameShell<T: ReconSample>(Arc<DecodedFrame<T>>);

/// An immutable decoded frame shared without copying its pixels.
#[derive(Debug)]
pub struct SharedFrame<T: ReconSample> {
    inner: Arc<DecodedFrame<T>>,
}
impl<T: ReconSample> SharedFrame<T> {
    crate::pub_getters! {
        "Takes the frame back when this is its last handle, keeping the handle's allocation for `Self::new_in`."
        #[must_use] fn into_frame_and_shell(self) -> Option<(DecodedFrame<T>, Option<SharedFrameShell<T>>)> => {
            let mut inner = self.inner;
            let Some(frame) = Arc::get_mut(&mut inner) else { return Arc::into_inner(inner).map(|f| (f, None)); };
            let vacant = DecodedFrame { info: frame.info, planes: FramePlanes::new(Plane::vacant(), None, None) };
            Some((core::mem::replace(frame, vacant), Some(SharedFrameShell(inner))))
        };
        "Wraps an owned decoded frame, reusing a retired handle's allocation when `shell` carries one."
        fn new_in(shell: Option<SharedFrameShell<T>>, frame: DecodedFrame<T>) -> Self => { if let Some(SharedFrameShell(mut inner)) = shell && let Some(slot) = Arc::get_mut(&mut inner) { *slot = frame; return Self { inner }; } Self::new(frame) };
        "Wraps an owned decoded frame in a shareable handle." fn new(frame: DecodedFrame<T>) -> Self => Self { inner: Arc::new(frame) };
        "Returns a second handle to the same frame storage without copying pixels." #[must_use] fn share(&self) -> Self => Self { inner: Arc::clone(&self.inner) };
        "Borrows the shared decoded frame." fn get(&self) -> &DecodedFrame<T> => &self.inner;
        "Borrows the shared frame as an immutable `FrameRef` without copying." fn as_frame_ref(&self) -> FrameRef<'_, T> => self.inner.as_frame_ref();
        "Takes the frame when this is its last handle, else drops this handle." #[must_use] fn into_inner(self) -> Option<DecodedFrame<T>> => Arc::into_inner(self.inner);
        "Returns the number of live handles sharing this frame storage." fn handle_count(&self) -> usize => Arc::strong_count(&self.inner);
    }
}
impl<T: ReconSample> core::ops::Deref for SharedFrame<T> {
    type Target = DecodedFrame<T>;
    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

fn validate_crop_alignment(fmt: PixelFormat, rect: PlaneRect) -> Result<()> {
    let (sx, sy) = (fmt.subsampling_x(), fmt.subsampling_y());
    if fmt.is_monochrome() || (rect.x().is_multiple_of(1 << sx) && rect.y().is_multiple_of(1 << sy))
    {
        Ok(())
    } else {
        Err(ReconError::CropOriginNotAligned {
            x: rect.x(),
            y: rect.y(),
            subsampling_x: sx,
            subsampling_y: sy,
        })
    }
}

fn validate_plane_samples<T: ReconSample>(
    backend: SimdBackend,
    plane: PlaneId,
    samples: &Plane<T>,
    max: u16,
) -> Result<()> {
    let vals = samples.samples();
    if !crate::sample_range::samples_exceed_with(backend, vals, max) {
        return Ok(());
    }
    let (sample_index, value) = vals
        .iter()
        .enumerate()
        .find_map(|(i, s)| (s.to_u16() > max).then_some((i, s.to_u16())))
        .unwrap_or((0, max));
    Err(ReconError::SampleOutOfRange {
        plane,
        sample_index,
        value,
        max,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sz(w: usize, h: usize) -> PlaneSize {
        PlaneSize::new(w, h).unwrap()
    }
    fn rc(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
        PlaneRect::new(x, y, w, h).unwrap()
    }
    fn pl<T: ReconSample>(w: usize, h: usize, v: T) -> Plane<T> {
        Plane::from_vec(sz(w, h), w, rc(0, 0, w, h), vec![v; w * h]).unwrap()
    }
    fn info(bd: BitDepth, fmt: PixelFormat, w: usize, h: usize) -> DecodedFrameInfo {
        DecodedFrameInfo::new(OutputIndex::new(0), bd, fmt, sz(w, h), rc(0, 0, w, h)).unwrap()
    }

    #[test]
    fn frame_construction_storage_validation_and_shared_handles() {
        use BitDepth::{Eight as B8, Ten as B10};
        use PixelFormat::{Monochrome as Mono, Yuv420, Yuv422, Yuv444};

        let mono = crate::test_frame(
            info(B8, Mono, 4, 2),
            FramePlanes::new(pl(4, 2, 7u8), None, None),
        )
        .unwrap();
        assert_eq!((mono.output_index().get(), mono.pixel_format()), (0, Mono));
        assert!(mono.u().is_none() && mono.v().is_none());
        let yi = DecodedFrameInfo::new(OutputIndex::new(3), B8, Yuv420, sz(5, 3), rc(0, 0, 5, 3))
            .unwrap();
        let yuv = crate::test_frame(
            yi,
            FramePlanes::new(pl(5, 3, 10u8), Some(pl(3, 2, 20u8)), Some(pl(3, 2, 30u8))),
        )
        .unwrap();
        assert_eq!(
            (
                yuv.output_index().get(),
                yuv.u().map(Plane::visible_size),
                yuv.v().map(Plane::visible_size)
            ),
            (3, Some(sz(3, 2)), Some(sz(3, 2)))
        );
        let si = info(B8, Yuv420, 4, 4)
            .with_storage_luma_size(sz(8, 8))
            .unwrap();
        for mismatch in [None, Some(PlaneId::Y), Some(PlaneId::U), Some(PlaneId::V)] {
            let mk = |id| {
                let vis = if id == PlaneId::Y { 4 } else { 2 };
                let st = if mismatch == Some(id) { vis } else { vis * 2 };
                Plane::from_vec(sz(st, st), st, rc(0, 0, vis, vis), vec![0u8; st * st]).unwrap()
            };
            let res = crate::test_frame(
                si,
                FramePlanes::new(mk(PlaneId::Y), Some(mk(PlaneId::U)), Some(mk(PlaneId::V))),
            );
            match mismatch {
                Some(p) => assert!(
                    matches!(res, Err(ReconError::PlaneStorageSizeMismatch { plane, expected, actual }) if plane == p && expected.width() == actual.width() * 2)
                ),
                None => assert_eq!(res.unwrap().info().storage_luma_size(), sz(8, 8)),
            }
        }
        let errs = [
            crate::test_frame(
                info(B8, Mono, 4, 2),
                FramePlanes::new(pl(4, 2, 0u8), Some(pl(2, 1, 0u8)), None),
            )
            .unwrap_err(),
            crate::test_frame(
                info(B8, Yuv444, 2, 2),
                FramePlanes::new(pl(2, 2, 0u8), None, Some(pl(2, 2, 0u8))),
            )
            .unwrap_err(),
            crate::test_frame(
                info(B8, Mono, 4, 4),
                FramePlanes::new(pl(4, 3, 0u8), None, None),
            )
            .unwrap_err(),
            crate::test_frame(
                info(B8, Yuv422, 5, 3),
                FramePlanes::new(pl(5, 3, 0u8), Some(pl(2, 3, 0u8)), Some(pl(3, 3, 0u8))),
            )
            .unwrap_err(),
            DecodedFrameInfo::new(OutputIndex::new(0), B8, Mono, sz(4, 4), rc(1, 1, 4, 4))
                .unwrap_err(),
            DecodedFrameInfo::new(OutputIndex::new(0), B8, Yuv420, sz(6, 4), rc(1, 0, 4, 4))
                .unwrap_err(),
            crate::test_frame(
                info(B10, Mono, 2, 2),
                FramePlanes::new(pl(2, 2, 0u8), None, None),
            )
            .unwrap_err(),
            crate::test_frame(
                info(B10, Mono, 2, 2),
                FramePlanes::new(pl(2, 2, 1024u16), None, None),
            )
            .unwrap_err(),
        ];
        assert!(matches!(
            errs,
            [
                ReconError::UnexpectedChromaPlane { plane: PlaneId::U },
                ReconError::MissingChromaPlane { plane: PlaneId::U },
                ReconError::PlaneSizeMismatch {
                    plane: PlaneId::Y,
                    ..
                },
                ReconError::PlaneSizeMismatch {
                    plane: PlaneId::U,
                    ..
                },
                ReconError::VisibleRectOutOfBounds { .. },
                ReconError::CropOriginNotAligned {
                    x: 1,
                    y: 0,
                    subsampling_x: 1,
                    subsampling_y: 1
                },
                ReconError::SampleTypeUnsupportedBitDepth {
                    sample_type: "u8",
                    bit_depth: B10
                },
                ReconError::SampleOutOfRange {
                    plane: PlaneId::Y,
                    sample_index: 0,
                    value: 1024,
                    max: 1023
                },
            ]
        ));
        let shared = SharedFrame::new(mono);
        let survivor = shared.share();
        assert_eq!(
            (shared.handle_count(), shared.get().y().samples().as_ptr()),
            (2, survivor.get().y().samples().as_ptr())
        );
        drop(shared);
        assert!(
            survivor.handle_count() == 1 && survivor.get().y().samples().iter().all(|&s| s == 7)
        );
    }
}
