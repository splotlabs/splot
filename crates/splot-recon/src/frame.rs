// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable decoded output frame model.

use std::sync::Arc;

use crate::intra_dc_math::validate_sample_type;
use crate::{
    BitDepth, FrameRef, OutputIndex, PixelFormat, Plane, PlaneId, PlaneRect, PlaneSize, ReconError,
    ReconSample, Result,
};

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
    /// Creates decoded output frame metadata after validating crop geometry.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(
        output_index: OutputIndex,
        bit_depth: BitDepth,
        pixel_format: PixelFormat,
        coded_luma_size: PlaneSize,
        visible_luma_rect: PlaneRect,
    ) -> Result<Self> {
        visible_luma_rect.ensure_within(coded_luma_size)?;
        validate_crop_alignment(pixel_format, visible_luma_rect)?;

        Ok(Self {
            output_index,
            bit_depth,
            pixel_format,
            coded_luma_size,
            storage_luma_size: coded_luma_size,
            visible_luma_rect,
        })
    }

    /// Returns the repository-owned zero-based output emission index.
    pub const fn output_index(self) -> OutputIndex {
        self.output_index
    }

    /// Returns the decoded sample bit depth.
    pub const fn bit_depth(self) -> BitDepth {
        self.bit_depth
    }

    /// Returns the decoded output pixel format.
    pub const fn pixel_format(self) -> PixelFormat {
        self.pixel_format
    }

    /// Returns the coded luma frame size from AV2 § 6.17.4.1.
    pub const fn coded_luma_size(self) -> PlaneSize {
        self.coded_luma_size
    }

    /// Sets reconstruction storage dimensions without changing the header size or crop.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn with_storage_luma_size(mut self, storage: PlaneSize) -> Result<Self> {
        PlaneRect::new(
            0,
            0,
            self.coded_luma_size.width(),
            self.coded_luma_size.height(),
        )?
        .ensure_within(storage)?;
        self.storage_luma_size = storage;
        Ok(self)
    }

    /// Returns the complete reconstruction storage size, including MI padding.
    pub const fn storage_luma_size(self) -> PlaneSize {
        self.storage_luma_size
    }

    /// Returns the visible luma crop rectangle.
    pub const fn visible_luma_rect(self) -> PlaneRect {
        self.visible_luma_rect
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
    /// Creates a plane set for later decoded-frame validation.
    pub const fn new(y: Plane<T>, u: Option<Plane<T>>, v: Option<Plane<T>>) -> Self {
        Self { y, u, v }
    }

    /// Returns the Y plane.
    pub const fn y(&self) -> &Plane<T> {
        &self.y
    }

    pub(crate) fn into_parts(self) -> (Plane<T>, Option<Plane<T>>, Option<Plane<T>>) {
        (self.y, self.u, self.v)
    }

    /// Returns the U plane when present.
    pub const fn u(&self) -> Option<&Plane<T>> {
        self.u.as_ref()
    }

    /// Returns the V plane when present.
    pub const fn v(&self) -> Option<&Plane<T>> {
        self.v.as_ref()
    }

    /// Returns a plane by identifier.
    pub const fn plane(&self, plane: PlaneId) -> Option<&Plane<T>> {
        match plane {
            PlaneId::Y => Some(&self.y),
            PlaneId::U => self.u.as_ref(),
            PlaneId::V => self.v.as_ref(),
        }
    }
}

/// The sample buffers of one frame's planes, kept for the next frame's.
#[derive(Debug, Default)]
pub struct FramePlaneSamples<T: ReconSample> {
    planes: [crate::PlaneBuf<T>; 3],
    pub(crate) pool: Option<std::sync::Arc<crate::PlanePool>>,
}

impl<T: ReconSample> FramePlaneSamples<T> {
    /// Collects one frame's plane buffers, absent chroma included.
    #[must_use]
    pub fn new(
        y: crate::PlaneBuf<T>,
        u: Option<crate::PlaneBuf<T>>,
        v: Option<crate::PlaneBuf<T>>,
    ) -> Self {
        Self {
            planes: [y, u.unwrap_or_default(), v.unwrap_or_default()],
            pool: None,
        }
    }

    /// Names the pool this set's storage returns to.
    #[must_use]
    pub fn with_pool(mut self, pool: Option<&std::sync::Arc<crate::PlanePool>>) -> Self {
        self.pool = pool.map(std::sync::Arc::clone);
        self
    }

    /// Returns the buffers to the pool this set names, or frees them.
    pub fn release(mut self) {
        if let Some(pool) = self.pool.take() {
            for plane in &mut self.planes {
                pool.recycle(core::mem::take(plane));
            }
        }
    }

    /// Takes the buffer kept for `plane`, leaving nothing behind.
    #[must_use]
    pub fn take(&mut self, plane: PlaneId) -> crate::PlaneBuf<T> {
        core::mem::take(&mut self.planes[plane.index()])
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
        if let Self::Eight(samples) = core::mem::take(self) {
            samples
        } else {
            FramePlaneSamples::default()
        }
    }

    pub(crate) fn take_ten(&mut self) -> FramePlaneSamples<u16> {
        if let Self::Ten(samples) = core::mem::take(self) {
            samples
        } else {
            FramePlaneSamples::default()
        }
    }
}

/// Immutable decoded output frame made of owned planes.
#[derive(Debug, Eq, PartialEq)]
pub struct DecodedFrame<T: ReconSample> {
    info: DecodedFrameInfo,
    planes: FramePlanes<T>,
}

impl<T: ReconSample> DecodedFrame<T> {
    /// Creates a decoded output frame after validating AV2-derived invariants.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn try_new(info: DecodedFrameInfo, planes: FramePlanes<T>) -> Result<Self> {
        Self::validate(info, &planes, true)?;
        Ok(Self { info, planes })
    }

    pub(crate) const fn from_validated(info: DecodedFrameInfo, planes: FramePlanes<T>) -> Self {
        Self { info, planes }
    }

    pub(crate) fn validate(
        info: DecodedFrameInfo,
        planes: &FramePlanes<T>,
        samples: bool,
    ) -> Result<()> {
        validate_sample_type::<T>(info.bit_depth)?;
        let luma_visible = info.visible_luma_rect.size();
        let chroma_visible = info.pixel_format.chroma_size(luma_visible)?;
        let chroma_storage = info.pixel_format.chroma_size(info.storage_luma_size)?;
        let max = info.bit_depth.max_sample();
        for (plane, exp_vis, exp_sto) in [
            (PlaneId::Y, Some(luma_visible), Some(info.storage_luma_size)),
            (PlaneId::U, chroma_visible, chroma_storage),
            (PlaneId::V, chroma_visible, chroma_storage),
        ] {
            match (exp_vis, planes.plane(plane)) {
                (None, Some(_)) => return Err(ReconError::UnexpectedChromaPlane { plane }),
                (Some(_), None) => return Err(ReconError::MissingChromaPlane { plane }),
                (Some(expected), Some(actual)) => {
                    if actual.visible_size() != expected {
                        return Err(ReconError::PlaneSizeMismatch {
                            plane,
                            expected: expected.into(),
                            actual: actual.visible_size().into(),
                        });
                    }
                    if samples {
                        validate_plane_samples(plane, actual, max)?;
                    }
                    if let Some(storage) = exp_sto
                        && storage != actual.storage_size()
                    {
                        return Err(ReconError::PlaneStorageSizeMismatch {
                            plane,
                            expected: storage.into(),
                            actual: actual.storage_size().into(),
                        });
                    }
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// Hands this frame's sample buffers to the frame that replaces it.
    #[must_use]
    pub fn into_plane_samples(self) -> FramePlaneSamples<T> {
        let FramePlanes { y, u, v } = self.planes;
        FramePlaneSamples {
            planes: [
                y.into_samples(),
                u.map(Plane::into_samples).unwrap_or_default(),
                v.map(Plane::into_samples).unwrap_or_default(),
            ],
            pool: None,
        }
    }

    /// Returns the decoded output frame metadata.
    pub const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    /// Returns the repository-owned zero-based output emission index.
    pub const fn output_index(&self) -> OutputIndex {
        self.info.output_index
    }

    /// Returns the decoded sample bit depth.
    pub const fn bit_depth(&self) -> BitDepth {
        self.info.bit_depth
    }

    /// Returns the decoded output pixel format.
    pub const fn pixel_format(&self) -> PixelFormat {
        self.info.pixel_format
    }

    /// Returns the coded luma frame size from AV2 § 6.17.4.1.
    pub const fn coded_luma_size(&self) -> PlaneSize {
        self.info.coded_luma_size
    }

    /// Returns the visible luma crop rectangle.
    pub const fn visible_luma_rect(&self) -> PlaneRect {
        self.info.visible_luma_rect
    }

    /// Returns the Y plane.
    pub const fn y(&self) -> &Plane<T> {
        &self.planes.y
    }

    /// Returns the U plane when present.
    pub const fn u(&self) -> Option<&Plane<T>> {
        self.planes.u.as_ref()
    }

    /// Returns the V plane when present.
    pub const fn v(&self) -> Option<&Plane<T>> {
        self.planes.v.as_ref()
    }

    /// Returns a plane by identifier.
    pub const fn plane(&self, plane: PlaneId) -> Option<&Plane<T>> {
        self.planes.plane(plane)
    }

    /// Borrows the whole frame as an immutable `FrameRef` without copying.
    pub fn as_frame_ref(&self) -> FrameRef<'_, T> {
        FrameRef::from_parts(
            self.info,
            self.planes.y().as_plane_ref(),
            self.planes.u().map(Plane::as_plane_ref),
            self.planes.v().map(Plane::as_plane_ref),
        )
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
    /// Wraps an owned decoded frame in a shareable handle.
    pub fn new(frame: DecodedFrame<T>) -> Self {
        Self {
            inner: Arc::new(frame),
        }
    }

    /// Returns a second handle to the same frame storage without copying pixels.
    #[must_use]
    pub fn share(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Borrows the shared decoded frame.
    pub fn get(&self) -> &DecodedFrame<T> {
        &self.inner
    }

    /// Borrows the shared frame as an immutable `FrameRef` without copying.
    pub fn as_frame_ref(&self) -> FrameRef<'_, T> {
        self.inner.as_frame_ref()
    }

    /// Takes the frame back when this is its last handle, keeping the handle's allocation so `Self::new_in` can wrap a later frame without one.
    #[must_use]
    pub fn into_frame_and_shell(self) -> Option<(DecodedFrame<T>, Option<SharedFrameShell<T>>)> {
        let mut inner = self.inner;
        let Some(frame) = Arc::get_mut(&mut inner) else {
            return Arc::into_inner(inner).map(|frame| (frame, None));
        };
        let vacant = DecodedFrame {
            info: frame.info,
            planes: FramePlanes::new(crate::plane::Plane::vacant(), None, None),
        };
        let taken = core::mem::replace(frame, vacant);
        Some((taken, Some(SharedFrameShell(inner))))
    }

    /// Takes the frame when this is its last handle, else drops this handle.
    #[must_use]
    pub fn into_inner(self) -> Option<DecodedFrame<T>> {
        Arc::into_inner(self.inner)
    }

    /// Wraps an owned decoded frame, in a retired handle's allocation when `shell` carries one.
    pub fn new_in(shell: Option<SharedFrameShell<T>>, frame: DecodedFrame<T>) -> Self {
        let Some(SharedFrameShell(mut inner)) = shell else {
            return Self::new(frame);
        };
        match Arc::get_mut(&mut inner) {
            Some(slot) => {
                *slot = frame;
                Self { inner }
            }
            None => Self::new(frame),
        }
    }

    /// Returns the number of live handles sharing this frame storage.
    pub fn handle_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}

impl<T: ReconSample> core::ops::Deref for SharedFrame<T> {
    type Target = DecodedFrame<T>;

    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

fn validate_crop_alignment(pixel_format: PixelFormat, rect: PlaneRect) -> Result<()> {
    if pixel_format.is_monochrome() {
        return Ok(());
    }
    let (sub_x, sub_y) = (pixel_format.subsampling_x(), pixel_format.subsampling_y());
    if rect.x().is_multiple_of(1_usize << sub_x) && rect.y().is_multiple_of(1_usize << sub_y) {
        Ok(())
    } else {
        Err(ReconError::CropOriginNotAligned {
            x: rect.x(),
            y: rect.y(),
            subsampling_x: sub_x,
            subsampling_y: sub_y,
        })
    }
}

fn validate_plane_samples<T: ReconSample>(
    plane: PlaneId,
    samples: &Plane<T>,
    max: u16,
) -> Result<()> {
    let values = samples.samples();
    if !crate::workspace::samples_exceed(values, max) {
        return Ok(());
    }
    let (sample_index, value) = values
        .iter()
        .enumerate()
        .find_map(|(sample_index, sample)| {
            let value = sample.to_u16();
            (value > max).then_some((sample_index, value))
        })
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
        let mono = DecodedFrame::try_new(
            info(BitDepth::Eight, PixelFormat::Monochrome, 4, 2),
            FramePlanes::new(pl(4, 2, 7u8), None, None),
        )
        .unwrap();
        assert_eq!(
            (
                mono.output_index().get(),
                mono.pixel_format(),
                mono.u().is_none(),
                mono.v().is_none()
            ),
            (0, PixelFormat::Monochrome, true, true)
        );

        let yuv = DecodedFrame::try_new(
            DecodedFrameInfo::new(
                OutputIndex::new(3),
                BitDepth::Eight,
                PixelFormat::Yuv420,
                sz(5, 3),
                rc(0, 0, 5, 3),
            )
            .unwrap(),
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

        let stor_info = info(BitDepth::Eight, PixelFormat::Yuv420, 4, 4)
            .with_storage_luma_size(sz(8, 8))
            .unwrap();
        for mismatch in [None, Some(PlaneId::Y), Some(PlaneId::U), Some(PlaneId::V)] {
            let mk = |id| {
                let vis = if id == PlaneId::Y { 4 } else { 2 };
                let st = if mismatch == Some(id) { vis } else { vis * 2 };
                Plane::from_vec(sz(st, st), st, rc(0, 0, vis, vis), vec![0u8; st * st]).unwrap()
            };
            let res = DecodedFrame::try_new(
                stor_info,
                FramePlanes::new(mk(PlaneId::Y), Some(mk(PlaneId::U)), Some(mk(PlaneId::V))),
            );
            match mismatch {
                Some(p) => assert!(
                    matches!(res, Err(ReconError::PlaneStorageSizeMismatch { plane, expected, actual }) if plane == p && expected.width() == actual.width() * 2)
                ),
                None => assert_eq!(res.unwrap().info().storage_luma_size(), sz(8, 8)),
            }
        }

        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Eight, PixelFormat::Monochrome, 4, 2),
                FramePlanes::new(pl(4, 2, 0u8), Some(pl(2, 1, 0u8)), None)
            ),
            Err(ReconError::UnexpectedChromaPlane { plane: PlaneId::U })
        ));
        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Eight, PixelFormat::Yuv444, 2, 2),
                FramePlanes::new(pl(2, 2, 0u8), None, Some(pl(2, 2, 0u8)))
            ),
            Err(ReconError::MissingChromaPlane { plane: PlaneId::U })
        ));
        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Eight, PixelFormat::Monochrome, 4, 4),
                FramePlanes::new(pl(4, 3, 0u8), None, None)
            ),
            Err(ReconError::PlaneSizeMismatch {
                plane: PlaneId::Y,
                ..
            })
        ));
        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Eight, PixelFormat::Yuv422, 5, 3),
                FramePlanes::new(pl(5, 3, 0u8), Some(pl(2, 3, 0u8)), Some(pl(3, 3, 0u8)))
            ),
            Err(ReconError::PlaneSizeMismatch {
                plane: PlaneId::U,
                ..
            })
        ));
        assert!(matches!(
            DecodedFrameInfo::new(
                OutputIndex::new(0),
                BitDepth::Eight,
                PixelFormat::Monochrome,
                sz(4, 4),
                rc(1, 1, 4, 4)
            ),
            Err(ReconError::VisibleRectOutOfBounds { .. })
        ));
        assert!(matches!(
            DecodedFrameInfo::new(
                OutputIndex::new(0),
                BitDepth::Eight,
                PixelFormat::Yuv420,
                sz(6, 4),
                rc(1, 0, 4, 4)
            ),
            Err(ReconError::CropOriginNotAligned {
                x: 1,
                y: 0,
                subsampling_x: 1,
                subsampling_y: 1
            })
        ));
        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Ten, PixelFormat::Monochrome, 2, 2),
                FramePlanes::new(pl(2, 2, 0u8), None, None)
            ),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        ));
        assert!(matches!(
            DecodedFrame::try_new(
                info(BitDepth::Ten, PixelFormat::Monochrome, 2, 2),
                FramePlanes::new(pl(2, 2, 1024u16), None, None)
            ),
            Err(ReconError::SampleOutOfRange {
                plane: PlaneId::Y,
                sample_index: 0,
                value: 1024,
                max: 1023
            })
        ));

        let shared = SharedFrame::new(mono);
        assert_eq!(shared.handle_count(), 1);
        let survivor = shared.share();
        assert_eq!(
            (shared.handle_count(), shared.get().y().samples().as_ptr()),
            (2, survivor.get().y().samples().as_ptr())
        );
        drop(shared);
        assert_eq!(survivor.handle_count(), 1);
        assert!(survivor.get().y().samples().iter().all(|&s| s == 7));
        drop(survivor);
    }
}
