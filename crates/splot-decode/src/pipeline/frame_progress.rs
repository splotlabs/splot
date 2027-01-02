// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row-granular publication of one pending frame's filtered samples.

#![allow(
    unsafe_code,
    reason = "disjoint filter stripes write directly into one canonical frame allocation"
)]

use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::slice;
use core::sync::atomic::{AtomicUsize, Ordering, fence};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use splot_parallel::{AbortOnUnwind, CompletionCell, WatermarkCell};
use splot_recon::{CurrentFrameWorkspace, DecodedFrameInfo, PlaneId, PlaneSize, ReconSample};

use super::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::error::{DecodeError, Result};
use crate::pipeline::invariant;
use crate::support::decode_buffers::DecodeBuffers;

const UNCLAIMED: usize = usize::MAX;
const RELEASED: usize = usize::MAX - 1;
const FROZEN: usize = WatermarkCell::FAILED - 1;

pub_structs! {
    #[derive(Clone, Copy, Default)]
    struct StripeProgress { end: usize, landed: bool, leased: bool, holds: u32 }
    struct ProgressLayout { stripes: Vec<StripeProgress>, direct_aligned: bool, freezing: bool, prefix: usize, direct_landed: usize }
    pub(crate) struct FrameProgressCore {
        buffers: Option<Arc<DecodeBuffers>>, layout: OnceLock<Mutex<ProgressLayout>>, border_publish: Mutex<usize>,
        border_target: AtomicUsize, spare_stripes: Mutex<Vec<StripeProgress>>, published_luma_rows: WatermarkCell,
        terminal_published: CompletionCell<()>, luma_height: usize, subsampling_y: usize, info: DecodedFrameInfo,
        frontier: AtomicUsize,
    }
    pub(crate) struct FrontierState {
        subsampling_y: usize, luma_height: usize, plane_heights: [Option<usize>; 3],
        final_luma_rows: usize, released_luma_rows: usize, commit_start: [usize; 3], commit_starts: [usize; 3],
        commit_lease: Option<usize>, commit_range: Option<(usize, usize)>,
        precompute_leases: Vec<(usize, usize, usize)>, deblock_lease: Option<(usize, PlaneId, usize, usize)>,
    }
}

gen_structs! {
    #[derive(Clone, Copy)]
    struct PlaneStorage[T] {
        backing: NonNull<T>, backing_len: usize, coded_origin: usize, samples: NonNull<T>,
        len: usize, stride: usize, height: usize, size: PlaneSize, border: u16,
    }
    struct DirectPlaneRegion[T] {
        samples: NonNull<T>, len: usize, width: usize, stride: usize, frame_height: usize, origin_y: usize, end_y: usize,
    }
    pub(crate) struct DirectPlaneTarget[T: ReconSample] {
        region: DirectPlaneRegion<T>, progress: Arc<FrameProgress<T>>, stripe: usize, deblocked: bool,
    }
    pub(crate) struct DirectStripeTarget[T: ReconSample] { planes: [Option<DirectPlaneTarget<T>>; 3] }
    pub(crate) struct DirectStripeLease[T: ReconSample] {
        progress: Arc<FrameProgress<T>>, stripe: usize, submitted: bool, target: Option<DirectStripeTarget<T>>,
    }
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct PublishedPlane['a, T] {
        pub(crate) backing: &'a [T], pub(crate) coded_origin: usize,
        #[cfg(test)] pub(crate) samples: &'a [T],
        pub(crate) stride: usize, pub(crate) size: PlaneSize, pub(crate) rows: usize, pub(crate) border: u16,
    }
    /// One pending frame's filtered workspace and its published-row watermark.
    pub(crate) struct FrameProgress[T: ReconSample] {
        core: FrameProgressCore, workspace: Mutex<Option<CurrentFrameWorkspace<T>>>, planes: [Option<PlaneStorage<T>>; 3],
    }
    pub(crate) struct DeblockPlaneLease[T: ReconSample] {
        pub(crate) samples: splot_recon::LentRows<T>,
        pub(crate) stride: usize, pub(crate) width: usize, pub(crate) height: usize, pub(crate) y_origin: usize,
    }
    pub(crate) struct FrontierRows[T: ReconSample] { progress: Arc<FrameProgress<T>>, state: FrontierState }
    /// A shared borrow of one frame's published filtered prefix.
    #[derive(Clone, Copy)]
    pub struct PublishedFrame['a, T: ReconSample] {
        progress: &'a FrameProgress<T>, luma_rows: NonZeroUsize, chroma_rows: usize,
    }
}

unsafe impl<T: ReconSample> Send for PlaneStorage<T> {} // SAFETY: FrameProgress synchronizes disjoint stripe and published slice access.
unsafe impl<T: ReconSample> Sync for PlaneStorage<T> {} // SAFETY: FrameProgress synchronizes disjoint stripe and published slice access.
unsafe impl<T: Send> Send for DirectPlaneRegion<T> {} // SAFETY: FrameProgress synchronizes disjoint stripe and published slice access.

impl<T: ReconSample> core::ops::Deref for FrameProgress<T> {
    type Target = FrameProgressCore;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl<T: ReconSample> core::ops::Deref for FrontierRows<T> {
    type Target = FrontierState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl<T: ReconSample> core::ops::DerefMut for FrontierRows<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}
impl<T: ReconSample> Drop for DirectPlaneTarget<T> {
    fn drop(&mut self) {
        self.progress.core.release_direct_hold(self.stripe);
    }
}
impl<T: ReconSample> Drop for DirectStripeLease<T> {
    fn drop(&mut self) {
        if !self.submitted {
            self.progress.core.release_direct_hold(self.stripe);
        }
    }
}
impl<T: ReconSample> Drop for FrontierRows<T> {
    fn drop(&mut self) {
        self.state.release_on_drop(&self.progress.core);
    }
}
impl<T: ReconSample> core::fmt::Debug for PublishedFrame<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PublishedFrame")
    }
}

impl<T: ReconSample> DirectPlaneTarget<T> {
    def_fns! {
        pub(crate) const fn width(&self) -> usize => self.region.width;
        pub(crate) const fn stride(&self) -> usize => self.region.stride;
        pub(crate) const fn frame_height(&self) -> usize => self.region.frame_height;
        pub(crate) const fn origin_y(&self) -> usize => self.region.origin_y;
        #[inline] pub(crate) const fn end_y(&self) -> usize => self.region.end_y;
        pub(crate) const fn holds_deblocked(&self) -> bool => self.deblocked;
        #[inline] pub(crate) fn samples(&self) -> &[T] => {
            // SAFETY: leased to this target alone; `&self` excludes `samples_mut`.
            unsafe { slice::from_raw_parts(self.region.samples.as_ptr(), self.region.len) }
        };
        #[inline] pub(crate) fn samples_mut(&mut self) -> &mut [T] => {
            // SAFETY: disjoint checked stripes are lent once each; the whole workspace only with none leased.
            unsafe { slice::from_raw_parts_mut(self.region.samples.as_ptr(), self.region.len) }
        };
        #[cfg(any(test, feature = "block-evidence"))]
        #[inline] pub(crate) fn row(&self, y: usize) -> Option<&[T]> => {
            let start = y.checked_sub(self.region.origin_y)?.checked_mul(self.region.stride)?;
            self.samples().get(start..start.checked_add(self.region.width)?)
        };
    }
}

#[cfg(test)]
impl<T: ReconSample> DirectPlaneTarget<T> {
    pub(crate) fn u8_samples_mut(&mut self) -> Option<&mut [u8]> {
        T::u8_slice_mut(self.samples_mut())
    }
}

impl<T: ReconSample> DirectStripeTarget<T> {
    def_fns! {
        pub(crate) fn get(&self, plane: PlaneId) -> Option<&DirectPlaneTarget<T>> => self.planes[plane.index()].as_ref();
        pub(crate) fn get_mut(&mut self, plane: PlaneId) -> Option<&mut DirectPlaneTarget<T>> => self.planes[plane.index()].as_mut();
        #[cfg(test)] pub(crate) fn take(&mut self, plane: PlaneId) -> Option<DirectPlaneTarget<T>> => self.planes[plane.index()].take();
        pub(crate) fn planes_mut(&mut self) -> [&mut Option<DirectPlaneTarget<T>>; 3] => { let [y, u, v] = &mut self.planes; [y, u, v] };
    }
}

impl<T: ReconSample> DirectStripeLease<T> {
    def_fns! {
        pub(crate) fn take_target(&mut self) -> Option<DirectStripeTarget<T>> => self.target.take();
        /// Runs `write` on the stripe's rows as a workspace band. `write` must not move the band out, because its rows are free again after the call.
        pub(crate) fn with_band[R](self, write: impl FnOnce(&mut CurrentFrameWorkspace<T>) -> Result<R>) -> Result<R> => {
            let target = self.target.as_ref().ok_or_else(live_direct_lease)?;
            let mut band = self.progress.lend_band(target.planes.each_ref().map(|p| p.as_ref().map(|p| (p.origin_y(), p.end_y()))))?;
            write(&mut band)
        };
        pub(crate) fn submit(mut self) -> bool => { drop(self.target.take()); self.submitted = self.progress.core.publish_direct(self.stripe, &mut |p, n| self.progress.extend_prefix_borders(p, n)); self.submitted };
    }
}

impl ProgressLayout {
    def_fns! { fn all_direct_extended(&self) -> bool => self.direct_aligned && !self.stripes.is_empty() && self.direct_landed == self.stripes.len() && self.prefix == self.stripes.len(); }
}

impl FrameProgressCore {
    def_fns! {
        fn new(info: DecodedFrameInfo, buffers: Option<&Arc<DecodeBuffers>>) -> Self => Self {
            buffers: buffers.cloned(), layout: OnceLock::new(), border_publish: Mutex::new(0), border_target: AtomicUsize::new(0),
            spare_stripes: Mutex::new(Vec::new()), published_luma_rows: WatermarkCell::new(), terminal_published: CompletionCell::new(),
            luma_height: info.storage_luma_size().height(), subsampling_y: usize::from(info.pixel_format().subsampling_y()),
            info, frontier: AtomicUsize::new(UNCLAIMED),
        };
        fn reset(&mut self, info: DecodedFrameInfo) => {
            if let Some(layout) = self.layout.take() { *self.spare_stripes.get_mut() = layout.into_inner().stripes; }
            self.spare_stripes.get_mut().clear();
            (*self.border_publish.get_mut(), *self.border_target.get_mut(), *self.frontier.get_mut()) = (0, 0, UNCLAIMED);
            (self.info, self.luma_height, self.subsampling_y) = (info, info.storage_luma_size().height(), usize::from(info.pixel_format().subsampling_y()));
            self.published_luma_rows.reset(); self.terminal_published.reset();
        };
        pub(crate) fn buffers(&self) -> Option<&Arc<DecodeBuffers>> => self.buffers.as_ref();
        pub(crate) const fn info(&self) -> DecodedFrameInfo => self.info;
        pub(crate) fn publish_terminal(&self, filtered: bool) => { self.published_luma_rows.publish(if filtered { FROZEN } else { WatermarkCell::FAILED }); let _ = self.terminal_published.set(()); };
        pub(crate) fn is_terminal(&self) -> bool => self.terminal_published.is_set();
        pub(crate) fn wait_terminal(&self) => { let () = self.terminal_published.wait(); };
        fn begin_checked(&self, has_ws: bool, ranges: &[(usize, usize)]) -> Result<()> => {
            let inv = crate::filters::wienerns_lr::recon::lr_pipeline_state_error;
            let mut next = 0usize;
            for &(start, end) in ranges { if start != next || end <= start { return Err(inv()); } next = end; }
            if !has_ws || self.layout.get().is_some() { return Err(inv()); }
            let mut stripes = core::mem::take(&mut *self.spare_stripes.lock());
            stripes.try_reserve_exact(ranges.len()).map_err(|_| splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context: "filter stripe layout" })?;
            stripes.extend(ranges.iter().map(|&(_, end)| StripeProgress { end, ..StripeProgress::default() }));
            let direct_aligned = ranges.iter().take(ranges.len().saturating_sub(1)).all(|&(_, end)| end.is_multiple_of(1 << self.subsampling_y));
            self.layout.set(Mutex::new(ProgressLayout { stripes, direct_aligned, freezing: false, prefix: 0, direct_landed: 0 })).map_err(|_| inv())
        };
        fn try_lease_stripe(&self, stripe: usize, build: &mut dyn FnMut(usize, usize, usize, usize) -> Option<u32>) -> Option<bool> => {
            let mut layout = self.layout.get()?.lock();
            if layout.freezing || !layout.direct_aligned || layout.stripes.get(stripe)?.landed || layout.stripes.get(stripe)?.leased { return None; }
            let (start, end, frontier) = (if stripe == 0 { 0 } else { layout.stripes.get(stripe - 1)?.end }, layout.stripes.get(stripe)?.end, self.frontier.load(Ordering::Acquire));
            if end > frontier { return None; }
            let holds = build(start, end, start >> self.subsampling_y, end.div_ceil(1 << self.subsampling_y))?;
            let slot = layout.stripes.get_mut(stripe)?;
            (slot.leased, slot.holds) = (true, holds);
            Some(frontier != UNCLAIMED)
        };
        fn readable_rows(&self, plane: PlaneId, rows: usize) -> usize =>
            if plane == PlaneId::Y { rows } else if rows == self.luma_height { rows.div_ceil(1 << self.subsampling_y) } else { rows >> self.subsampling_y };
        fn release_direct_hold(&self, stripe: usize) => {
            let Some(layout) = self.layout.get() else { return };
            let mut layout = layout.lock();
            if let Some(st) = layout.stripes.get_mut(stripe) { st.holds = st.holds.saturating_sub(1); if st.holds == 0 { st.leased = false; } }
        };
        fn publish_rows(&self, rows: usize, extend: &mut dyn FnMut(usize, usize)) => {
            self.border_target.fetch_max(rows, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            loop {
                let Some(mut ext) = self.border_publish.try_lock() else { return };
                while self.border_target.load(Ordering::Acquire) > *ext {
                    let target = self.border_target.load(Ordering::Acquire);
                    extend(*ext, target);
                    *ext = target; self.published_luma_rows.publish(target);
                }
                drop(ext);
                fence(Ordering::SeqCst);
                if self.border_target.load(Ordering::SeqCst) <= self.published_luma_rows.current() { return; }
            }
        };
        fn publish_direct(&self, stripe: usize, extend: &mut dyn FnMut(usize, usize)) -> bool => {
            let Some(layout) = self.layout.get() else { return false };
            let (prev, rows) = {
                let mut layout = layout.lock();
                let Some(entry) = layout.stripes.get_mut(stripe) else { return false };
                if entry.holds != 1 { return false; }
                (entry.holds, entry.leased) = (0, false); layout.direct_landed += 1;
                (prefix_rows(&layout), complete_stripe(&mut layout, stripe))
            };
            if rows > prev { self.publish_rows(rows, extend); }
            true
        };
        pub(crate) fn published_luma_rows(&self) -> usize => {
            let pub_rows = self.published_luma_rows.current();
            if pub_rows == WatermarkCell::FAILED { 0 } else { pub_rows.min(self.luma_height) }
        };
        fn lock_unpublished(&self) -> Result<Option<parking_lot::MutexGuard<'_, ProgressLayout>>> => {
            let (layout, rel) = (self.layout.get().map(Mutex::lock), self.frontier.compare_exchange(UNCLAIMED, RELEASED, Ordering::AcqRel, Ordering::Acquire));
            if layout.as_ref().is_some_and(|l| prefix_rows(l) != 0 || l.stripes.iter().any(|s| s.leased))
                || rel.is_err_and(|f| f != RELEASED) || self.published_luma_rows.current() != 0
            { return Err(live_direct_lease()); }
            Ok(layout)
        };
        fn prepare_freeze(&self, extend: &mut dyn FnMut(usize, usize)) -> Result<bool> => {
            if !matches!(self.frontier.load(Ordering::Acquire), UNCLAIMED | RELEASED) { return Err(live_direct_lease()); }
            let Some(layout) = self.layout.get() else { return Ok(false); };
            let (all_direct, published) = {
                let mut layout = layout.lock();
                if layout.stripes.iter().any(|s| s.leased) { return Err(live_direct_lease()); }
                layout.freezing = true;
                (layout.all_direct_extended(), prefix_rows(&layout))
            };
            if all_direct || published > 0 {
                let mut ext = self.border_publish.lock();
                extend(*ext, self.luma_height); *ext = self.luma_height;
                return Ok(true);
            }
            Ok(false)
        };
        fn claim_frontier(&self, plane_heights: [Option<usize>; 3]) -> Option<FrontierState> => {
            self.frontier.compare_exchange(UNCLAIMED, 0, Ordering::AcqRel, Ordering::Acquire).ok()?;
            Some(FrontierState {
                subsampling_y: self.subsampling_y, luma_height: self.luma_height, plane_heights,
                final_luma_rows: 0, released_luma_rows: 0, commit_start: [usize::MAX; 3], commit_starts: [usize::MAX; 3],
                commit_lease: None, commit_range: None, precompute_leases: Vec::new(), deblock_lease: None,
            })
        };
        fn published_prefix(&self) -> Option<(NonZeroUsize, usize)> => {
            let rows = self.published_luma_rows.current();
            if rows == FROZEN || rows == WatermarkCell::FAILED { return None; }
            let luma_rows = NonZeroUsize::new(rows.min(self.luma_height))?;
            self.layout.get()?;
            Some((luma_rows, self.readable_rows(PlaneId::U, luma_rows.get())))
        };
    }
}

impl<T: ReconSample> FrameProgress<T> {
    #[cfg(test)]
    pub(crate) fn new(info: DecodedFrameInfo) -> Result<Self> {
        Self::from_workspace(
            CurrentFrameWorkspace::new_recycled_for_frame(
                info,
                &mut splot_recon::FramePlaneSamples::default(),
                true,
            )?,
            None,
        )
    }
    #[cfg(test)]
    pub(crate) fn publish(&self, stripe: usize) {
        let Some(layout) = self.layout.get() else {
            return;
        };
        let rows = complete_stripe(&mut layout.lock(), stripe);
        self.core
            .publish_rows(rows, &mut |p, n| self.extend_prefix_borders(p, n));
    }

    def_fns! {
        pub(crate) fn is_terminal(&self) -> bool => self.core.is_terminal();
        pub(crate) fn plane_storage_sizes(&self) -> [Option<PlaneSize>; 3] => self.planes.map(|p| p.map(|s| s.size));
        pub(crate) fn from_workspace(mut ws: CurrentFrameWorkspace<T>, buffers: Option<&Arc<DecodeBuffers>>) -> Result<Self> => {
            let (info, planes) = (ws.info(), plane_table(&mut ws)?);
            Ok(Self { core: FrameProgressCore::new(info, buffers), workspace: Mutex::new(Some(ws)), planes })
        };
        pub(crate) fn reset(&mut self, mut ws: CurrentFrameWorkspace<T>) -> Result<()> => {
            let (info, planes) = (ws.info(), plane_table(&mut ws)?);
            self.core.reset(info); self.planes = planes; *self.workspace.get_mut() = Some(ws);
            Ok(())
        };
        pub(crate) fn begin(&self, ranges: &[(usize, usize)]) -> Result<()> => { let ws = self.workspace.lock(); self.core.begin_checked(ws.is_some(), ranges) };
        pub(crate) fn direct_stripe(self: &Arc<Self>, stripe: usize) -> Option<DirectStripeLease<T>> => {
            let mut regions = None;
            let deblocked = self.core.try_lease_stripe(stripe, &mut |start, end, cs, ce| {
                let (y, u, v) = (self.direct_region(PlaneId::Y, start, end)?, self.direct_region(PlaneId::U, cs, ce), self.direct_region(PlaneId::V, cs, ce));
                if u.is_some() != v.is_some() { return None; }
                let holds = 2 + u32::from(u.is_some()) + u32::from(v.is_some());
                regions = Some([Some(y), u, v]);
                Some(holds)
            })?;
            let planes = regions?.map(|r| r.map(|region| DirectPlaneTarget { region, progress: Arc::clone(self), stripe, deblocked }));
            Some(DirectStripeLease { progress: Arc::clone(self), stripe, submitted: false, target: Some(DirectStripeTarget { planes }) })
        };
        fn direct_region(&self, plane: PlaneId, start: usize, end: usize) -> Option<DirectPlaneRegion<T>> => {
            let st = self.planes[plane.index()]?;
            if start >= end || end > st.height { return None; }
            let (start_sample, len) = (start.checked_mul(st.stride)?, (end - start).checked_mul(st.stride)?);
            if start_sample.checked_add(len)? > st.len { return None; }
            let samples = NonNull::new(st.samples.as_ptr().wrapping_add(start_sample))?;
            Some(DirectPlaneRegion { samples, len, width: st.size.width(), stride: st.stride, frame_height: st.height, origin_y: start, end_y: end })
        };
        /// Lends rows `start..end` of a plane, with their stride. The caller holds them alone until the rows are dropped.
        fn lend_rows(self: &Arc<Self>, plane: PlaneId, start: usize, end: usize) -> Option<(splot_recon::LentRows<T>, usize)> => {
            let region = self.direct_region(plane, start, end)?;
            // SAFETY: `direct_region` checked the rows against the storage that `self` keeps alive. A frontier lends only rows past `final_luma_rows` that no other lease covers, and a stripe lease lends only its own stripe.
            Some((unsafe { splot_recon::LentRows::lend(region.samples, region.len, Arc::clone(self) as Arc<dyn Send + Sync>) }, region.stride))
        };
        fn lend_band(self: &Arc<Self>, ranges: [Option<(usize, usize)>; 3]) -> Result<CurrentFrameWorkspace<T>> => {
            let mut planes = [None, None, None];
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let Some((start, end)) = ranges[plane.index()] else { continue };
                let (rows, stride) = self.lend_rows(plane, start, end).ok_or_else(live_direct_lease)?;
                planes[plane.index()] = Some((rows, start, stride));
            }
            Ok(CurrentFrameWorkspace::lend_band(self.core.info, planes)?)
        };
        fn published_plane(&self, plane: PlaneId, rows: usize) -> Option<PublishedPlane<'_, T>> => {
            let st = self.planes[plane.index()]?;
            let rows = rows.min(self.core.readable_rows(plane, self.core.published_luma_rows())).min(st.height);
            let ab = if st.coded_origin > 0 { splot_recon::PLANE_BORDER } else { 0 };
            let end_rows = if rows == 0 { 0 } else if rows == st.height { st.height + 2 * ab } else { ab + rows };
            let backing_len = end_rows.checked_mul(st.stride)?.min(st.backing_len);
            let backing = unsafe { slice::from_raw_parts(st.backing.as_ptr(), backing_len) }; // SAFETY: published rows and extended borders below rows are immutable and disjoint.
            #[cfg(test)]
            let samples = {
                let slen = if rows == 0 { 0 } else { rows.checked_mul(st.stride)?.min(backing.len().saturating_sub(st.coded_origin)) };
                backing.get(st.coded_origin..st.coded_origin + slen).unwrap_or_default()
            };
            Some(PublishedPlane { backing, coded_origin: st.coded_origin, #[cfg(test)] samples, stride: st.stride, size: st.size, rows, border: st.border })
        };
        fn extend_prefix_borders(&self, prev_luma: usize, new_luma: usize) => {
            if new_luma <= prev_luma { return; }
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let Some(st) = self.planes[plane.index()] else { continue };
                let border = usize::from(st.border);
                if border == 0 { continue; }
                let shift = usize::from(plane != PlaneId::Y) * self.core.subsampling_y;
                let (start, end) = (prev_luma >> shift, if new_luma == self.core.luma_height { st.height } else { (new_luma >> shift).min(st.height) });
                if start >= end { continue; }
                let (bstart, bend) = (if start == 0 { 0 } else { border + start }, if end == st.height { st.height + 2 * border } else { border + end });
                let (off, len) = (bstart * st.stride, (bend - bstart) * st.stride);
                if off + len > st.backing_len { continue; }
                let slice = unsafe { slice::from_raw_parts_mut(st.backing.as_ptr().wrapping_add(off), len) }; // SAFETY: caller holds `border_publish`; rows past published watermark are landed, unleased and unread, and `with_unpublished_workspace` refuses once any stripe lands.
                splot_recon::extend_plane_borders_slice(slice, bstart, st.stride, st.size.width(), st.height, start, end);
            }
        };
        pub(crate) fn with_unpublished_workspace[R](&self, f: impl FnOnce(&mut CurrentFrameWorkspace<T>) -> R) -> Result<R> => {
            let _layout = self.core.lock_unpublished()?;
            let mut ws = self.workspace.lock();
            Ok(f(ws.as_mut().ok_or_else(taken_workspace)?))
        };
        pub(crate) fn freeze_workspace(&self, writer: FrameSlotWriter<T>) -> Result<()> => {
            if !core::ptr::eq(Arc::as_ptr(&writer.progress), self) { return Err(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into()); }
            let borders_ready = self.core.prepare_freeze(&mut |p, n| self.extend_prefix_borders(p, n))?;
            let mut ws = self.workspace.lock();
            let guard = AbortOnUnwind;
            let frame = finish_freeze_workspace(ws.as_mut().ok_or_else(taken_workspace)?, borders_ready)?;
            *ws = None; drop(ws); writer.complete(frame); drop(guard);
            Ok(())
        };
        pub(crate) fn freeze(&mut self) -> Result<splot_recon::DecodedFrame<T>> => {
            let all_direct = self.core.layout.get_mut().is_some_and(|l| l.get_mut().all_direct_extended());
            let mut ws = self.workspace.get_mut().take().ok_or_else(taken_workspace)?;
            finish_freeze_workspace(&mut ws, all_direct)
        };
        pub(crate) fn frontier_rows(self: &Arc<Self>) -> Option<FrontierRows<T>> =>
            Some(FrontierRows { state: self.core.claim_frontier(self.planes.map(|p| p.map(|s| s.height)))?, progress: Arc::clone(self) });
    }
}

type PlaneRanges = [Option<(usize, usize)>; 3];

impl FrontierState {
    def_fns! {
        pub(crate) const fn final_luma_rows(&self) -> usize => self.final_luma_rows;
        fn shift(&self, plane: PlaneId) -> usize => usize::from(plane != PlaneId::Y) * self.subsampling_y;
        fn release_on_drop(&self, core: &FrameProgressCore) => {
            if self.commit_lease.is_none() && self.precompute_leases.is_empty() && self.deblock_lease.is_none() { core.frontier.store(RELEASED, Ordering::Release); }
        };
        fn overlaps_deblock(&self, plane: PlaneId, start: usize, end: usize) -> bool =>
            self.deblock_lease.is_some_and(|(_, dp, ds, de)| dp == plane && start < de && ds < end);
        fn overlaps_precompute(&self, sh: usize, h: usize, start: usize, end: usize) -> bool =>
            self.precompute_leases.iter().any(|&(_, pt, pb)| start < pb.div_ceil(1 << sh).min(h) && (pt >> sh) < end);
        fn can_write(&self, plane: PlaneId, start: usize, end: usize) -> bool =>
            (start << self.shift(plane)) >= self.final_luma_rows && end <= self.commit_start[plane.index()] && !self.overlaps_deblock(plane, start, end);
        pub(crate) fn publish_final_rows(&mut self, rows: usize) -> bool => {
            let rows = rows.min(self.luma_height);
            if self.deblock_lease.is_some() || rows < self.final_luma_rows || [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().any(|p| rows.div_ceil(1 << self.shift(p)) > self.commit_start[p.index()]) { return false; }
            self.final_luma_rows = rows; true
        };
        fn release_rows_on(&mut self, core: &FrameProgressCore, luma_end: usize) -> bool => {
            if luma_end < self.released_luma_rows || luma_end > self.final_luma_rows { return false; }
            self.released_luma_rows = luma_end; core.frontier.store(luma_end, Ordering::Release); true
        };
        fn update_commit_starts(&mut self) => {
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let sh = self.shift(plane);
                self.commit_start[plane.index()] = self.commit_starts[plane.index()].min(self.precompute_leases.iter().map(|&(_, top, _)| top >> sh).min().unwrap_or(usize::MAX));
            }
        };
        fn plan_commit(&self, top: usize, rows: usize) -> Result<Option<(usize, [usize; 3], PlaneRanges)>> => {
            if self.commit_lease.is_some() { return Err(live_direct_lease()); }
            let (bottom, mut starts, mut ranges) = (top.saturating_add(rows), [usize::MAX; 3], [None, None, None]);
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let Some(h) = self.plane_heights[plane.index()] else { continue };
                let sh = self.shift(plane);
                let (start, end) = ((top >> sh).saturating_sub(1), bottom.div_ceil(1 << sh).min(h));
                if start < self.final_luma_rows.div_ceil(1 << sh) || self.overlaps_deblock(plane, start, end) { return Err(live_direct_lease()); }
                if self.overlaps_precompute(sh, h, start, end) { return Ok(None); }
                (starts[plane.index()], ranges[plane.index()]) = (start, Some((start, end)));
            }
            Ok(Some((bottom, starts, ranges)))
        };
        fn plan_precompute(&self, top: usize, rows: usize) -> Option<(usize, PlaneRanges)> => {
            let bottom = top.saturating_add(rows).min(self.luma_height);
            if top >= bottom { return None; }
            let mut ranges = [None, None, None];
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let Some(h) = self.plane_heights[plane.index()] else { continue };
                let sh = self.shift(plane);
                let (start, end) = (top >> sh, bottom.div_ceil(1 << sh).min(h));
                if start < self.final_luma_rows.div_ceil(1 << sh) || self.overlaps_precompute(sh, h, start, end) || self.overlaps_deblock(plane, start, end)
                    || self.commit_range.filter(|_| self.commit_lease.is_some()).is_some_and(|(ct, cb)| start < cb.div_ceil(1 << sh).min(h) && (ct >> sh).saturating_sub(1) < end)
                { return None; }
                ranges[plane.index()] = Some((start, end));
            }
            Some((bottom, ranges))
        };
        pub(crate) fn unlent_luma_rows(&self) -> usize =>
            [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().map(|p| self.commit_start[p.index()].saturating_mul(1 << self.shift(p))).min().unwrap_or(usize::MAX);
    }
}

impl<T: ReconSample> FrontierRows<T> {
    def_fns! {
        pub(crate) fn info(&self) -> DecodedFrameInfo => self.progress.core.info;
        pub(crate) fn plane_size(&self, plane: PlaneId) -> Option<(usize, usize)> => { let st = self.progress.planes[plane.index()]?; Some((st.size.width(), st.height)) };
        pub(crate) fn plane_stride(&self, plane: PlaneId) -> Option<usize> => Some(self.progress.planes[plane.index()]?.stride);
        pub(crate) fn with_plane_rows_mut[R](&mut self, plane: PlaneId, start: usize, end: usize, f: impl FnOnce(&mut [T], usize, usize, usize, usize) -> R) -> Option<R> => {
            if !self.state.can_write(plane, start, end) { return None; }
            let region = self.progress.direct_region(plane, start, end)?;
            // SAFETY: rows from `final_luma_rows` up to `commit_start` are owned exclusively by this frontier; freeze/reset refuse while it lives.
            let samples = unsafe { slice::from_raw_parts_mut(region.samples.as_ptr(), region.len) };
            Some(f(samples, region.stride, region.width, region.frame_height, start))
        };
        pub(crate) fn copy_rows_from(&mut self, src: &CurrentFrameWorkspace<T>, luma_rows: core::ops::Range<usize>) -> splot_recon::Result<()> => {
            let geom = || splot_recon::ReconError::ArithmeticOverflow { context: "deblocked source row geometry" };
            if src.info() != self.progress.core.info || luma_rows.start > luma_rows.end { return Err(geom()); }
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                if self.progress.planes[plane.index()].is_none() { continue; }
                let (sp, sh) = (src.plane(plane)?, self.state.shift(plane));
                let (start, end) = (luma_rows.start >> sh, luma_rows.end.div_ceil(1 << sh));
                let (stride, rows) = (sp.stride_samples(), sp.rows(start, end)?);
                self.with_plane_rows_mut(plane, start, end, |dst, dst_st, wid, _, _| {
                    if dst_st == stride { dst.copy_from_slice(rows); }
                    else { for (dr, sr) in dst.chunks_exact_mut(dst_st).zip(rows.chunks_exact(stride)) { dr[..wid].copy_from_slice(&sr[..wid]); } }
                    Some(())
                }).flatten().ok_or_else(geom)?;
            }
            Ok(())
        };
        pub(crate) fn append_rows(&self, plane: PlaneId, start: usize, end: usize, out: &mut splot_recon::PlaneBuf<T>) -> Option<()> => {
            let scale = 1 << self.state.shift(plane);
            if start < self.state.released_luma_rows.div_ceil(scale) || end > self.state.final_luma_rows.div_ceil(scale) { return None; }
            let region = self.progress.direct_region(plane, start, end)?;
            // SAFETY: final rows at or past `released_luma_rows` are viewed by no stripe or reader, and no deblock pass writes below `final_luma_rows`.
            out.append_samples(unsafe { slice::from_raw_parts(region.samples.as_ptr(), region.len) });
            Some(())
        };
        pub(crate) fn release_rows(&mut self, luma_end: usize) -> bool => self.state.release_rows_on(&self.progress.core, luma_end);
        pub(crate) fn try_lend_commit_rows(&mut self, top: usize, rows: usize) -> Result<Option<CurrentFrameWorkspace<T>>> => {
            let Some((bottom, starts, ranges)) = self.state.plan_commit(top, rows)? else { return Ok(None); };
            let band = self.progress.lend_band(ranges)?;
            (self.state.commit_starts, self.state.commit_range, self.state.commit_lease) = (starts, Some((top, bottom)), band.lent_luma_addr());
            self.state.update_commit_starts();
            Ok(Some(band))
        };
        pub(crate) fn lend_commit_rows(&mut self, top: usize, rows: usize) -> Result<CurrentFrameWorkspace<T>> =>
            self.try_lend_commit_rows(top, rows)?.ok_or_else(live_direct_lease);
        pub(crate) fn try_lend_precompute_rows(&mut self, top: usize, rows: usize) -> Result<Option<CurrentFrameWorkspace<T>>> => {
            let Some((bottom, ranges)) = self.state.plan_precompute(top, rows) else { return Ok(None); };
            let band = self.progress.lend_band(ranges)?;
            self.state.precompute_leases.push((band.lent_luma_addr().ok_or_else(live_direct_lease)?, top, bottom));
            self.state.update_commit_starts();
            Ok(Some(band))
        };
        pub(crate) fn return_commit_rows(&mut self, band: CurrentFrameWorkspace<T>) -> Result<()> => {
            if self.state.commit_lease.is_none() || band.lent_luma_addr() != self.state.commit_lease { return Err(live_direct_lease()); }
            drop(band);
            (self.state.commit_lease, self.state.commit_starts, self.state.commit_range) = (None, [usize::MAX; 3], None);
            self.state.update_commit_starts();
            Ok(())
        };
        pub(crate) fn lend_deblock_rows(&mut self, plane: PlaneId, start: usize, end: usize) -> Option<DeblockPlaneLease<T>> => {
            if self.state.deblock_lease.is_some() || !self.state.can_write(plane, start, end) { return None; }
            let ((wid, hgt), (samples, stride)) = (self.plane_size(plane)?, self.progress.lend_rows(plane, start, end)?);
            self.state.deblock_lease = Some((samples.as_ptr().addr(), plane, start, end));
            Some(DeblockPlaneLease { samples, stride, width: wid, height: hgt, y_origin: start })
        };
        pub(crate) fn return_deblock_rows(&mut self, lease: DeblockPlaneLease<T>) -> bool => {
            let Some((addr, _, _, _)) = self.state.deblock_lease else { return false; };
            if lease.samples.as_ptr().addr() != addr { return false; }
            drop(lease); self.state.deblock_lease = None; true
        };
        pub(crate) fn return_precompute_rows(&mut self, band: CurrentFrameWorkspace<T>) -> Result<()> => {
            let pos = band.lent_luma_addr().and_then(|a| self.state.precompute_leases.iter().position(|&(p, _, _)| p == a)).ok_or_else(live_direct_lease)?;
            drop(band); self.state.precompute_leases.swap_remove(pos); self.state.update_commit_starts();
            Ok(())
        };
    }
}

impl<'a, T: ReconSample> PublishedFrame<'a, T> {
    def_fns! {
        pub(crate) fn of_slot(slot: &'a RefFrameSlot<T>) -> Option<Self> => Self::of_progress(slot.progress()?);
        fn of_progress(progress: &'a FrameProgress<T>) -> Option<Self> => {
            let (luma_rows, chroma_rows) = progress.core.published_prefix()?;
            Some(Self { progress, luma_rows, chroma_rows })
        };
        pub(crate) const fn info(self) -> DecodedFrameInfo => self.progress.core.info;
        pub(crate) fn plane(self, plane: PlaneId) -> Option<PublishedPlane<'a, T>> =>
            self.progress.published_plane(plane, if plane == PlaneId::Y { self.luma_rows.get() } else { self.chroma_rows });
    }
}

def_fns! {
    fn plane_table[T: ReconSample](ws: &mut CurrentFrameWorkspace<T>) -> Result<[Option<PlaneStorage<T>>; 3]> => {
        let mut planes = [None, None, None];
        for (idx, view) in ws.padded_planes_mut()?.into_iter().enumerate() {
            let Some((backing, backing_len, coded_origin, stride, size, border)) = view else { continue };
            let len = size.height() * stride;
            if coded_origin.checked_add(len).is_none_or(|end| end > backing_len) { continue; }
            let Some(samples) = NonNull::new(backing.as_ptr().wrapping_add(coded_origin)) else { continue };
            planes[idx] = Some(PlaneStorage { backing, backing_len, coded_origin, samples, len, stride, height: size.height(), size, border });
        }
        Ok(planes)
    };
    fn finish_freeze_workspace[T: ReconSample](ws: &mut CurrentFrameWorkspace<T>, borders_ready: bool) -> Result<splot_recon::DecodedFrame<T>> =>
        Ok(ws.freeze_in_place_clamped_with_borders(borders_ready)?);
    fn prefix_rows(layout: &ProgressLayout) -> usize =>
        layout.prefix.checked_sub(1).and_then(|last| layout.stripes.get(last).map(|s| s.end)).unwrap_or_default();
    fn complete_stripe(layout: &mut ProgressLayout, stripe: usize) -> usize => {
        if let Some(s) = layout.stripes.get_mut(stripe) {
            s.landed = true;
            while layout.stripes.get(layout.prefix).is_some_and(|s| s.landed) { layout.prefix += 1; }
        }
        prefix_rows(layout)
    };
    #[inline] fn taken_workspace() -> DecodeError =>
        invariant("a pending frame's filtered workspace was read after the freeze took it");
    #[inline] fn live_direct_lease() -> DecodeError =>
        invariant("a pending frame froze while a filter stripe still owned its direct destination");
}

#[cfg(test)]
#[path = "frame_progress_tests.rs"]
mod tests;
