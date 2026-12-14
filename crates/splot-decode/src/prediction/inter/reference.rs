// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference-sample access for AV2 § 7.13.3 inter prediction.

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

macro_rules! ref_fn {
    ($( $(#[$a:meta])* $v:vis fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v fn $n($($p)*) -> $r $b)* };
}

pub_structs! { #[derive(Clone, Copy, Debug)] struct PublishedRows { luma: u32, chroma: u32, } }
impl PublishedRows {
    fn new(l: usize, c: usize) -> Self {
        Self {
            luma: u32::try_from(l).unwrap_or(u32::MAX),
            chroma: u32::try_from(c).unwrap_or(u32::MAX),
        }
    }
    const fn of(self, p: PlaneId) -> usize {
        (if matches!(p, PlaneId::Y) {
            self.luma
        } else {
            self.chroma
        }) as usize
    }
}

#[derive(Clone, Copy, Debug)]
enum SampleSource<'a, T: ReconSample> {
    Frozen(&'a DecodedFrame<T>),
    Publishing(PublishedStorage<'a, T>, PublishedRows),
    #[cfg(test)]
    ForcedBand(&'a DecodedFrame<T>, PublishedRows),
}

/// One reference frame's samples as one block's prediction reads them.
#[derive(Clone, Copy, Debug)]
pub struct ReferenceSamples<'a, T: ReconSample> {
    source: SampleSource<'a, T>,
    scalings: &'a [PlaneScaling; 2],
}

impl<'a, T: ReconSample> ReferenceSamples<'a, T> {
    #[cfg(test)]
    fn leaked_scalings(info: DecodedFrameInfo) -> &'static [PlaneScaling; 2] {
        let scalings = PlaneScaling::of_reference_planes(info, info.coded_luma_size());
        Box::leak(Box::new(scalings))
    }

    #[cfg(test)]
    pub(crate) fn settled(frame: &'a DecodedFrame<T>) -> Self {
        Self::settled_with(frame, Self::leaked_scalings(frame.info()))
    }

    #[cfg(test)]
    pub(crate) fn publishing(published: &PublishedFrame<'a, T>) -> Self {
        Self::publishing_with(published, Self::leaked_scalings(published.storage().info()))
    }

    pub(crate) const fn with_scalings(self, scalings: &'a [PlaneScaling; 2]) -> Self {
        Self { scalings, ..self }
    }

    ref_fn! {
        fn settled_with(frame: &'a DecodedFrame<T>, scalings: &'a [PlaneScaling; 2]) -> Self {
            let source = SampleSource::Frozen(frame);
            #[cfg(test)] let source = forced_band(frame).map_or(source, |rows| SampleSource::ForcedBand(frame, rows));
            Self { source, scalings }
        }
        fn publishing_with(p: &PublishedFrame<'a, T>, scalings: &'a [PlaneScaling; 2]) -> Self {
            Self { source: SampleSource::Publishing(p.storage(), PublishedRows::new(p.luma_rows(), p.chroma_rows())), scalings }
        }
        #[inline]
        pub(crate) fn scaling(self, plane: PlaneId) -> &'a PlaneScaling { &self.scalings[usize::from(plane != PlaneId::Y)] }
        pub(crate) fn info(self) -> DecodedFrameInfo {
            match self.source {
                SampleSource::Frozen(f) => f.info(),
                SampleSource::Publishing(s, _) => s.info(),
                #[cfg(test)] SampleSource::ForcedBand(f, _) => f.info(),
            }
        }
        pub(crate) fn plane_view(self, plane: PlaneId, last_row: i32, offset: ByteOffset) -> Result<PlaneSlice<'a, T>> {
            match self.settled_plane_view(plane) { Some(v) => Ok(v), None => self.banded_plane_view(plane, last_row, offset) }
        }
        #[inline]
        pub(crate) fn settled_plane_view(self, plane: PlaneId) -> Option<PlaneSlice<'a, T>> {
            let SampleSource::Frozen(frame) = self.source else { return None };
            PlaneSlice::of_plane(frame.plane(plane)?)
        }
        pub(super) fn banded_plane_view(self, plane: PlaneId, last_row: i32, offset: ByteOffset) -> Result<PlaneSlice<'a, T>> {
            let (frame, forced_rows) = match self.source {
                SampleSource::Publishing(storage, rows) => {
                    let rows = rows.of(plane);
                    let b = storage.plane(plane, rows).ok_or_else(|| missing_plane(offset))?;
                    ensure_published(rows, last_row, b.size, offset)?;
                    return PlaneSlice::from_published_padded(b.backing, b.coded_origin, b.stride, b.size.width(), b.size.height(), b.rows, b.border)
                        .map_err(|_| ref_err("inter_reference_plane_geometry", offset, "minimal inter motion compensation requires a reference plane whose storage covers its visible rectangle"));
                }
                SampleSource::Frozen(f) => (f, None),
                #[cfg(test)] SampleSource::ForcedBand(f, r) => (f, Some(r.of(plane))),
            };
            let b = frame.plane(plane).ok_or_else(|| missing_plane(offset))?;
            if let Some(rows) = forced_rows { ensure_published(rows, last_row, b.storage_size(), offset)?; }
            Ok(b.as_plane_ref())
        }
    }
}

/// A borrow of one reference slot's samples, held for one block's reads.
#[derive(Clone, Copy)]
pub enum HeldFrameSamples<'a, T: ReconSample> {
    /// The slot has settled; every row is final.
    Settled(&'a DecodedFrame<T>),
    /// The slot is still filtering; only its published prefix is final.
    Filtering(PublishedFrame<'a, T>),
}

impl<'a, T: ReconSample> HeldFrameSamples<'a, T> {
    ref_fn! {
        /// Resolves the held borrow into the samples blocks read, with the reference's per-frame `scalings`.
        pub fn samples(self, scalings: &'a [PlaneScaling; 2]) -> ReferenceSamples<'a, T> {
            match self { Self::Settled(f) => ReferenceSamples::settled_with(f, scalings), Self::Filtering(p) => ReferenceSamples::publishing_with(&p, scalings) }
        }
        /// The held frame's decoded geometry.
        pub fn info(&self) -> DecodedFrameInfo {
            match self { Self::Settled(f) => f.info(), Self::Filtering(p) => p.storage().info() }
        }
    }
}

ref_fn! {
    fn ensure_published(published: usize, last_row: i32, size: PlaneSize, offset: ByteOffset) -> Result<()> {
        if (last_row.max(0) as usize).saturating_add(1).min(size.height()) <= published { return Ok(()); }
        Err(ref_err("inter_reference_rows_unpublished", offset, "inter motion compensation requires every reference row it reads to have been published by the reference frame's filter phase"))
    }
    pub(crate) fn subpel_last_reference_row(p: &SubpelPredictParams) -> i32 { subpel_last_row(p.start_y, p.step_y, p.h, p.last_y) }
    pub(crate) fn subpel_last_row(start_y: i32, step_y: i32, height: usize, last_y: i32) -> i32 {
        let span = i64::from(step_y) * (height.saturating_sub(1) as i64);
        ((i64::from(start_y).saturating_add(span) >> SCALE_SUBPEL_BITS).saturating_add(SUBPEL_TAP_REACH)).min(i64::from(last_y)).max(0) as i32
    }
    pub(crate) fn compound_last_row(start_y: i32, step_y: i32, height: usize, last_y: i32) -> i32 {
        let reach = ((i64::from(COMPOUND_REFINE_REACH) * i64::from(step_y)) >> SCALE_SUBPEL_BITS) + 1;
        i64::from(subpel_last_row(start_y, step_y, height, last_y)).saturating_add(reach).clamp(0, i64::from(last_y).max(0)) as i32
    }
    pub(crate) fn warp_last_row(wp: [i32; 6], (px, py, bw, bh): (usize, usize, usize, usize), sx: u32, sy: u32, last_y: i32) -> i32 {
        let proj = |x: usize, y: usize| ((i64::from(wp[4]) * ((x as i64) << sx) + i64::from(wp[5]) * ((y as i64) << sy) + i64::from(wp[1])) >> sy) >> WARPEDMODEL_PREC_BITS;
        let (bot, rgt) = (py.saturating_add(bh), px.saturating_add(bw));
        proj(px, py).max(proj(rgt, py)).max(proj(px, bot)).max(proj(rgt, bot)).saturating_add(WARP_ROW_REACH).clamp(0, i64::from(last_y).max(0)) as i32
    }
    pub(crate) fn warp_plane_last_row(wp: [i32; 6], rect: (usize, usize, usize, usize), sx: u32, sy: u32, s: PlaneScaling) -> i32 {
        if s.is_scaled() { ALL_ROWS } else { warp_last_row(wp, rect, sx, sy, s.last_y) }
    }
    fn ref_err(code: &'static str, offset: ByteOffset, msg: &'static str) -> crate::error::DecodeError { unsupported_at(code, offset, msg, SPEC_MC) }
    fn missing_plane(offset: ByteOffset) -> crate::error::DecodeError {
        ref_err("inter_reference_missing_plane", offset, "minimal inter motion compensation requires the reference frame to carry every plane")
    }
}

#[cfg(test)]
static FORCE_BANDED_READS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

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
