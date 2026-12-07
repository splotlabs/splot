// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference-sample access for AV2 § 7.13.3 inter prediction.
//!
//! Feature tracking: `INFRA-DECODE-FRAME-PIPELINING`.
//!
//! [`ReferenceSamples`] reads either a settled [`DecodedFrame`] or a still-filtering
//! frame's published prefix, fail-closed against the last reachable row.

use splot_core::span::ByteOffset;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, PlaneId, PlaneSize, PlaneSlice, ReconSample,
    SubpelPredictParams,
};

use super::mv_scaling::PlaneScaling;
use super::{SPEC_MC, unsupported_at};
use crate::Result;
use crate::pipeline::frame_progress::{PublishedFrame, PublishedStorage};

pub(crate) const ALL_ROWS: i32 = i32::MAX;
const SCALE_SUBPEL_BITS: u32 = 10;
const WARPEDMODEL_PREC_BITS: u32 = 16;
const SUBPEL_TAP_REACH: i64 = 4;
const WARP_ROW_REACH: i64 = 7;
const COMPOUND_REFINE_REACH: i32 = 8;

/// How far down each plane of a partially published frame its samples are final.
#[derive(Clone, Copy, Debug)]
struct PublishedRows {
    luma: u32,
    chroma: u32,
}

impl PublishedRows {
    /// Saturates at `u32::MAX`, past every AV2 plane height.
    fn new(luma: usize, chroma: usize) -> Self {
        let rows = |rows: usize| u32::try_from(rows).unwrap_or(u32::MAX);
        Self {
            luma: rows(luma),
            chroma: rows(chroma),
        }
    }

    /// The published rows of `plane`.
    const fn of(self, plane: PlaneId) -> usize {
        (if matches!(plane, PlaneId::Y) {
            self.luma
        } else {
            self.chroma
        }) as usize
    }
}

/// Which storage a reference frame's samples currently live in.
#[derive(Clone, Copy, Debug)]
enum SampleSource<'a, T: ReconSample> {
    /// The frame has settled into its slot.
    Frozen(&'a DecodedFrame<T>),
    Publishing(PublishedStorage<'a, T>, PublishedRows),
    #[cfg(test)]
    ForcedBand(&'a DecodedFrame<T>, PublishedRows),
}

/// One reference frame's samples as one block's prediction reads them.
#[derive(Clone, Copy, Debug)]
pub struct ReferenceSamples<'a, T: ReconSample> {
    source: SampleSource<'a, T>,
    /// The per-frame [`PlaneScaling::of_reference_planes`] of this reference.
    scalings: &'a [PlaneScaling; 2],
}

impl<'a, T: ReconSample> ReferenceSamples<'a, T> {
    /// Reads a settled reference frame, every row of which is final.
    fn settled_with(frame: &'a DecodedFrame<T>, scalings: &'a [PlaneScaling; 2]) -> Self {
        let source = SampleSource::Frozen(frame);
        #[cfg(test)]
        let source =
            forced_band(frame).map_or(source, |rows| SampleSource::ForcedBand(frame, rows));
        Self { source, scalings }
    }

    #[cfg(test)]
    fn leaked_scalings(info: DecodedFrameInfo) -> &'static [PlaneScaling; 2] {
        let scalings = PlaneScaling::of_reference_planes(info, info.coded_luma_size());
        Box::leak(Box::new(scalings))
    }

    /// Reads a settled reference frame against a current frame of its own
    /// coded size.
    #[cfg(test)]
    pub(crate) fn settled(frame: &'a DecodedFrame<T>) -> Self {
        Self::settled_with(frame, Self::leaked_scalings(frame.info()))
    }

    /// Reads the published prefix of a still-filtering reference frame.
    fn publishing_with(published: &PublishedFrame<'a, T>, scalings: &'a [PlaneScaling; 2]) -> Self {
        Self {
            source: SampleSource::Publishing(
                published.storage(),
                PublishedRows::new(published.luma_rows(), published.chroma_rows()),
            ),
            scalings,
        }
    }

    /// Reads a still-filtering reference frame against a current frame of its
    /// own coded size.
    #[cfg(test)]
    pub(crate) fn publishing(published: &PublishedFrame<'a, T>) -> Self {
        Self::publishing_with(published, Self::leaked_scalings(published.storage().info()))
    }

    /// The same samples read through other per-frame `scalings`.
    pub(crate) const fn with_scalings(self, scalings: &'a [PlaneScaling; 2]) -> Self {
        Self { scalings, ..self }
    }

    /// The frame-constant § 7.13.3.18 scaling of `plane` against the current
    /// frame, before a block position and motion vector apply.
    #[inline]
    pub(crate) fn scaling(self, plane: PlaneId) -> &'a PlaneScaling {
        &self.scalings[usize::from(plane != PlaneId::Y)]
    }

    /// Returns the reference frame's decoded geometry.
    pub(crate) fn info(self) -> DecodedFrameInfo {
        match self.source {
            SampleSource::Frozen(frame) => frame.info(),
            SampleSource::Publishing(storage, _) => storage.info(),
            #[cfg(test)]
            SampleSource::ForcedBand(frame, _) => frame.info(),
        }
    }

    /// Borrows one reference plane over its reconstruction storage.
    ///
    /// `last_row` is the last row of this plane the caller's prediction can
    /// reach, or [`ALL_ROWS`] when the caller cannot bound it before the
    /// geometry exists.
    ///
    /// # Errors
    ///
    /// Returns a capability diagnostic when the reference is missing a plane or
    /// its storage does not cover the reconstruction extent, and a fail-closed
    /// diagnostic when a still-filtering reference has not published `last_row`.
    pub(crate) fn plane_view(
        self,
        plane: PlaneId,
        last_row: i32,
        offset: ByteOffset,
    ) -> Result<PlaneSlice<'a, T>> {
        match self.settled_plane_view(plane) {
            Some(view) => Ok(view),
            None => self.banded_plane_view(plane, last_row, offset),
        }
    }

    /// [`Self::plane_view`] of a settled reference, which needs no row bound;
    /// `None` for a publishing reference or a missing plane.
    #[inline]
    pub(crate) fn settled_plane_view(self, plane: PlaneId) -> Option<PlaneSlice<'a, T>> {
        let SampleSource::Frozen(frame) = self.source else {
            return None;
        };
        PlaneSlice::of_plane(frame.plane(plane)?)
    }

    /// [`Self::plane_view`] through the published-row check.
    pub(super) fn banded_plane_view(
        self,
        plane: PlaneId,
        last_row: i32,
        offset: ByteOffset,
    ) -> Result<PlaneSlice<'a, T>> {
        let (frame, forced_rows) = match self.source {
            SampleSource::Publishing(storage, rows) => {
                let rows = rows.of(plane);
                let backing = storage
                    .plane(plane, rows)
                    .ok_or_else(|| missing_plane(offset))?;
                let readable_rows = backing.rows;
                ensure_published(rows, last_row, backing.size, offset)?;
                return PlaneSlice::from_published_padded(
                    backing.backing,
                    backing.coded_origin,
                    backing.stride,
                    backing.size.width(),
                    backing.size.height(),
                    readable_rows,
                    backing.border,
                )
                .map_err(|_| plane_geometry(offset));
            }
            SampleSource::Frozen(frame) => (frame, None),
            #[cfg(test)]
            SampleSource::ForcedBand(frame, rows) => (frame, Some(rows.of(plane))),
        };
        let backing = frame.plane(plane).ok_or_else(|| missing_plane(offset))?;
        let size = backing.storage_size();
        if let Some(rows) = forced_rows {
            ensure_published(rows, last_row, size, offset)?;
        }
        Ok(backing.as_plane_ref())
    }
}

fn ensure_published(
    published: usize,
    last_row: i32,
    size: PlaneSize,
    offset: ByteOffset,
) -> Result<()> {
    let needed = (last_row.max(0) as usize)
        .saturating_add(1)
        .min(size.height());
    if needed <= published {
        return Ok(());
    }
    Err(unpublished_rows(offset))
}

/// Last reference row § 7.13.3.18 subpel prediction reads for `params`.
pub(crate) fn subpel_last_reference_row(params: &SubpelPredictParams) -> i32 {
    subpel_last_row(params.start_y, params.step_y, params.h, params.last_y)
}

/// Last reference row a § 7.13.3.18 subpel read reaches from vertical scaling alone.
pub(crate) fn subpel_last_row(start_y: i32, step_y: i32, height: usize, last_y: i32) -> i32 {
    let span = i64::from(step_y) * (height.saturating_sub(1) as i64);
    let last = (i64::from(start_y).saturating_add(span) >> SCALE_SUBPEL_BITS)
        .saturating_add(SUBPEL_TAP_REACH);
    last.min(i64::from(last_y)).max(0) as i32
}

/// Last reference row a § 7.13.3.16 compound plane prediction reads (including refine-MV/optflow reach).
pub(crate) fn compound_last_row(start_y: i32, step_y: i32, height: usize, last_y: i32) -> i32 {
    let reach = ((i64::from(COMPOUND_REFINE_REACH) * i64::from(step_y)) >> SCALE_SUBPEL_BITS) + 1;
    (i64::from(subpel_last_row(start_y, step_y, height, last_y)).saturating_add(reach))
        .clamp(0, i64::from(last_y).max(0)) as i32
}

/// Last reference row an unscaled § 7.13.3.19/20 warped plane prediction reads.
pub(crate) fn warp_last_row(
    warp_params: [i32; 6],
    (plane_x, plane_y, block_w, block_h): (usize, usize, usize, usize),
    sub_x: u32,
    sub_y: u32,
    last_y: i32,
) -> i32 {
    let projected = |x: usize, y: usize| {
        let source_x = (x as i64) << sub_x;
        let source_y = (y as i64) << sub_y;
        let destination = i64::from(warp_params[4]) * source_x
            + i64::from(warp_params[5]) * source_y
            + i64::from(warp_params[1]);
        (destination >> sub_y) >> WARPEDMODEL_PREC_BITS
    };
    let bottom = plane_y.saturating_add(block_h);
    let right = plane_x.saturating_add(block_w);
    projected(plane_x, plane_y)
        .max(projected(right, plane_y))
        .max(projected(plane_x, bottom))
        .max(projected(right, bottom))
        .saturating_add(WARP_ROW_REACH)
        .clamp(0, i64::from(last_y).max(0)) as i32
}

/// The last reference row one warped plane prediction reads, or [`ALL_ROWS`]
/// when § 7.13.3.20 resamples a scaled reference through the § 7.13.3.18
/// scaling, which [`warp_last_row`]'s corner projection does not bound.
pub(crate) fn warp_plane_last_row(
    warp_params: [i32; 6],
    plane_rect: (usize, usize, usize, usize),
    sub_x: u32,
    sub_y: u32,
    scaling: PlaneScaling,
) -> i32 {
    if scaling.is_scaled() {
        return ALL_ROWS;
    }
    warp_last_row(warp_params, plane_rect, sub_x, sub_y, scaling.last_y)
}

/// A borrow of one reference slot's samples, held for one block's reads.
///
/// A still-filtering frame lends the rows below the watermark it published
/// when the borrow was taken; the borrow takes no lock, so it may live across
/// that frame's later stripes and its freeze.
#[derive(Clone, Copy)]
pub enum HeldFrameSamples<'a, T: ReconSample> {
    /// The slot has settled; every row is final.
    Settled(&'a DecodedFrame<T>),
    /// The slot is still filtering; only its published prefix is final.
    Filtering(PublishedFrame<'a, T>),
}

impl<'a, T: ReconSample> HeldFrameSamples<'a, T> {
    /// Resolves the held borrow into the samples blocks read, with the
    /// reference's per-frame `scalings`.
    pub fn samples(self, scalings: &'a [PlaneScaling; 2]) -> ReferenceSamples<'a, T> {
        match self {
            Self::Settled(frame) => ReferenceSamples::settled_with(frame, scalings),
            Self::Filtering(published) => ReferenceSamples::publishing_with(&published, scalings),
        }
    }

    /// The held frame's decoded geometry.
    pub fn info(&self) -> DecodedFrameInfo {
        match self {
            Self::Settled(frame) => frame.info(),
            Self::Filtering(published) => published.storage().info(),
        }
    }
}

fn ref_err(code: &'static str, offset: ByteOffset, msg: &'static str) -> crate::error::DecodeError {
    unsupported_at(code, offset, msg, SPEC_MC)
}

fn missing_plane(offset: ByteOffset) -> crate::error::DecodeError {
    ref_err(
        "inter_reference_missing_plane",
        offset,
        "minimal inter motion compensation requires the reference frame to carry every plane",
    )
}

fn plane_geometry(offset: ByteOffset) -> crate::error::DecodeError {
    ref_err(
        "inter_reference_plane_geometry",
        offset,
        "minimal inter motion compensation requires a reference plane whose storage covers its visible rectangle",
    )
}

fn unpublished_rows(offset: ByteOffset) -> crate::error::DecodeError {
    ref_err(
        "inter_reference_rows_unpublished",
        offset,
        "inter motion compensation requires every reference row it reads to have been published by the reference frame's filter phase",
    )
}

#[cfg(test)]
static FORCE_BANDED_READS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Reads settled frames through the banded path, with the whole frame published.
///
/// The forced band changes no sample: it drives the same storage, geometry, and
/// admission check a pipelined read takes, with a watermark that admits every
/// row. Concurrent decodes therefore stay byte-identical while it is set.
#[cfg(test)]
pub(crate) fn set_forced_banded_reads(enabled: bool) {
    FORCE_BANDED_READS.store(enabled, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
fn forced_band<T: ReconSample>(frame: &DecodedFrame<T>) -> Option<PublishedRows> {
    if !FORCE_BANDED_READS.load(core::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let luma = frame.y().storage_size().height();
    Some(PublishedRows::new(
        luma,
        frame
            .plane(PlaneId::U)
            .map_or(luma, |plane| plane.storage_size().height()),
    ))
}

#[cfg(test)]
#[path = "reference_tests.rs"]
mod tests;
