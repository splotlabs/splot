// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference-sample access for AV2 § 7.13.3 inter prediction.

use splot_core::span::ByteOffset;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, PlaneId, PlaneSlice, ReconSample, SubpelPredictParams,
};

use super::mv_scaling::PlaneScaling;
use super::{SPEC_MC, unsupported_at};
use crate::Result;
use crate::pipeline::frame_progress::PublishedFrame;

pub(crate) const ALL_ROWS: i32 = i32::MAX;
const SCALE_SUBPEL_BITS: u32 = 10;
const WARPEDMODEL_PREC_BITS: u32 = 16;
const SUBPEL_TAP_REACH: i64 = 4;
const WARP_ROW_REACH: i64 = 7;
const COMPOUND_REFINE_REACH: i32 = 8;

macro_rules! ref_fn {
    ($( $(#[$a:meta])* $v:vis fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v fn $n($($p)*) -> $r $b)* };
}

/// One reference frame's planes as a row's prediction reads them.
#[derive(Debug)]
pub struct ReferencePlanes<'a, T: ReconSample> {
    views: [Option<PlaneSlice<'a, T>>; 3],
    info: DecodedFrameInfo,
    scalings: &'a [PlaneScaling; 2],
}

pub(crate) type ReferenceSamples<'a, T> = &'a ReferencePlanes<'a, T>;

impl<'a, T: ReconSample> ReferencePlanes<'a, T> {
    #[cfg(test)]
    pub(crate) fn leaked(held: HeldFrameSamples<'a, T>) -> ReferenceSamples<'a, T> {
        let info = held.info();
        let scalings = PlaneScaling::of_reference_planes(info, info.coded_luma_size());
        Box::leak(Box::new(held.samples(Box::leak(Box::new(scalings)))))
    }

    #[cfg(test)]
    pub(crate) fn settled(frame: &'a DecodedFrame<T>) -> ReferenceSamples<'a, T> {
        Self::leaked(HeldFrameSamples::Settled(frame))
    }

    ref_fn! {
        #[inline]
        pub(crate) fn scaling(&self, plane: PlaneId) -> &'a PlaneScaling { &self.scalings[usize::from(plane != PlaneId::Y)] }
        pub(crate) fn info(&self) -> DecodedFrameInfo { self.info }
        /// Borrows `plane` once its rows through `last_row` are published.
        #[inline]
        pub(crate) fn plane_view(&self, plane: PlaneId, last_row: i32, offset: ByteOffset) -> Result<&PlaneSlice<'a, T>> {
            let Some(view) = &self.views[plane.index()] else {
                return Err(ref_err("inter_reference_missing_plane", offset, "minimal inter motion compensation requires the reference frame to carry every plane"));
            };
            if (last_row.max(0) as usize).saturating_add(1).min(view.height()) > view.readable_rows() {
                return Err(ref_err("inter_reference_rows_unpublished", offset, "inter motion compensation requires every reference row it reads to have been published by the reference frame's filter phase"));
            }
            Ok(view)
        }
        /// Borrows `plane` when every row of it is final.
        #[inline]
        pub(crate) fn settled_plane_view(&self, plane: PlaneId) -> Option<&PlaneSlice<'a, T>> {
            #[cfg(test)] if FORCE_BANDED_READS.load(core::sync::atomic::Ordering::Relaxed) { return None; }
            self.views[plane.index()].as_ref().filter(|view| view.readable_rows() == view.height())
        }
    }
}

/// A borrow of one reference slot's samples, held for one row's reads.
#[derive(Clone, Copy)]
pub enum HeldFrameSamples<'a, T: ReconSample> {
    /// The slot has settled; every row is final.
    Settled(&'a DecodedFrame<T>),
    /// The slot is still filtering; only its published prefix is final.
    Filtering(PublishedFrame<'a, T>),
}

impl<'a, T: ReconSample> HeldFrameSamples<'a, T> {
    ref_fn! {
        /// Borrows every final row of the held planes, with the reference's per-frame `scalings`.
        pub fn samples(self, scalings: &'a [PlaneScaling; 2]) -> ReferencePlanes<'a, T> {
            let views = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| match self {
                Self::Settled(frame) => PlaneSlice::of_plane(frame.plane(plane)?),
                Self::Filtering(published) => {
                    let b = published.plane(plane)?;
                    PlaneSlice::from_published_padded(b.backing, b.coded_origin, b.stride, b.size.width(), b.size.height(), b.rows, b.border).ok()
                }
            });
            ReferencePlanes { views, info: self.info(), scalings }
        }
        /// The held frame's decoded geometry.
        pub fn info(&self) -> DecodedFrameInfo {
            match self { Self::Settled(f) => f.info(), Self::Filtering(p) => p.info() }
        }
    }
}

ref_fn! {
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
}

#[cfg(test)]
static FORCE_BANDED_READS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub(crate) fn set_forced_banded_reads(enabled: bool) {
    FORCE_BANDED_READS.store(enabled, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
#[path = "reference_tests.rs"]
mod tests;
