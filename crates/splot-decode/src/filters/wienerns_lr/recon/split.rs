// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Column split of one loop-filter stripe across idle workers: a shared deblocked ring, private part outputs and one landing.

use parking_lot::{
    MappedRwLockReadGuard, Mutex, RwLock, RwLockReadGuard, RwLockUpgradableReadGuard,
    RwLockWriteGuard,
};
use splot_core::simd::SimdBackend;
use splot_recon::{
    PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PlaneId, ReconSample,
    WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_LUMA_TAP_RADIUS,
};
use std::sync::Arc;

use super::rolling::{
    PartOutput, StripMeta, ensure_slice, give_split_ring, stage_deblocked_rows, take_split_ring,
    target_strip, with_part_output, with_worker_filter_scratch,
};
use super::{
    Cols, FilterSetupCore, GDF_READ_RADIUS, MI_SIZE, OwnedFilterJob, OwnedFilterSetup, PlaneStrips,
    StripeIo, StripePlan, lr_pipeline_state_error, setup_ref,
};
use crate::Result;
use crate::filters::cdef::{PlaneStrip, PlaneStripMut};
use crate::pipeline::frame_progress::{DirectStripeLease, DirectStripeTarget};

/// Luma width of the column segments a split stripe is cut into: a multiple of every superblock size.
const SPLIT_SEGMENT: usize = 256;
/// Luma columns a part filters beyond the columns it keeps. CDEF and CCSO read only the shared deblocked
/// ring; the filters after them read the part's own output, at most this far across the cut: luma LR taps
/// and classification, chroma LR taps and their luma window at 4:2:0 or 4:2:2, and GDF. Rounded up to the
/// 8-column CDEF block so chroma part edges stay on whole blocks.
const SPLIT_HALO: usize = {
    const fn wider(a: usize, b: usize) -> usize {
        if a > b { a } else { b }
    }
    let lr_luma = wider(
        wider(WIENER_NS_LUMA_TAP_RADIUS, PC_WIENER_FILTER_TAP_RADIUS),
        PC_WIENER_CLASSIFY_READ_RADIUS,
    );
    wider(
        wider(lr_luma, WIENER_NS_CHROMA_TAP_RADIUS << 1),
        GDF_READ_RADIUS,
    )
    .next_multiple_of(2 * MI_SIZE)
};
const _: () = assert!(
    SPLIT_HALO >> 1 >= WIENER_NS_CHROMA_TAP_RADIUS && SPLIT_SEGMENT.is_multiple_of(SPLIT_HALO)
);

gen_structs! {
    /// One stripe filtered by several workers, each keeping its own luma columns.
    pub(crate) struct SplitFilterStripe[T: ReconSample] { job: OwnedFilterJob<T>, parts: usize, ring: RwLock<Option<SharedRing<T>>>, landing: Mutex<Landing<T>> }
    /// Deblocked window rows of every plane a split stripe reads, staged once from the leased target.
    struct SharedRing[T: ReconSample] { planes: [Vec<T>; 3], window: [StripMeta; 3], stripe: [Option<StripMeta>; 3] }
    struct Landing[T: ReconSample] { claimed: Option<(DirectStripeLease<T>, DirectStripeTarget<T>)>, pending: usize, failed: bool }
}

impl FilterSetupCore {
    def_fns! {
        /// Column parts a stripe with `plan` takes when `wanted` workers could share it.
        fn split_parts(&self, plan: &StripePlan, wanted: usize) -> usize => {
            #[cfg(feature = "block-evidence")] if self.capture_active() { return 1; }
            if plan.in_place[0] { 1 } else { wanted.min(self.luma_width / SPLIT_SEGMENT).max(1) }
        };
        /// Luma columns kept by `part` of `parts`, cut at the segment boundary nearest an even share.
        fn part_cols(&self, part: usize, parts: usize) -> Cols => {
            let cut = |k: usize| match k { 0 => 0, k if k >= parts => usize::MAX, k => (k * self.luma_width / parts + SPLIT_SEGMENT / 2) / SPLIT_SEGMENT * SPLIT_SEGMENT };
            (cut(part), cut(part + 1))
        };
    }
}

impl<T: ReconSample> OwnedFilterSetup<T> {
    def_fns! {
        /// Filters luma columns `cols` of a split stripe into this worker's output, then lands them in the target.
        fn filter_part(&self, backend: SimdBackend, split: &SplitFilterStripe<T>, ring: &SharedRing<T>, cols: Cols, output: &mut PartOutput) -> Result<()> => {
            let ((fringes, plan), &(start, end)) = (&split.job.window, self.ranges.get(split.job.stripe).ok_or_else(lr_pipeline_state_error)?);
            let (touched, shared) = (self.touched_planes(plan, ring.stripe), ring.strips());
            let halo = if self.gdf_active || plan.blocks.iter().any(|r| !r.is_empty()) { SPLIT_HALO } else { 0 };
            let work = (cols.0.saturating_sub(halo), if cols.1 >= self.luma_width { usize::MAX } else { cols.1 + halo });
            let planes = [PlaneId::Y, PlaneId::U, PlaneId::V];
            let mut out: [Option<PlaneStripMut<'_, T>>; 3] = [None, None, None];
            for (p, buf) in output.planes.iter_mut().enumerate() {
                let Some(g) = ring.stripe[p].filter(|_| touched[p]) else { continue; };
                let samples = ensure_slice(buf.get::<T>(), g.rows * g.stride, planes[p], "split stripe output")?;
                stage_deblocked_rows(samples, (g.origin_y, g.origin_y + g.rows), shared[p].ok_or_else(lr_pipeline_state_error)?, planes[p], fringes, Some(self.plane_cols(p, work, g.width)))?;
                out[p] = Some(PlaneStripMut { samples, width: g.width, stride: g.stride, frame_height: g.frame_height, origin_y: g.origin_y, rows: g.rows });
            }
            let io = StripeIo { geom: ring.stripe, out, shared: Some(shared), cols, work };
            with_worker_filter_scratch(|scratch| self.filter_pass(backend, (start, end), plan, fringes, None, io, scratch))
        };
        fn land_columns(&self, target: &mut DirectStripeTarget<T>, output: &mut PartOutput, geom: [Option<StripMeta>; 3], touched: [bool; 3], cols: Cols) -> Result<()> => {
            for (p, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                let Some(g) = geom[p].filter(|_| touched[p]) else { continue; };
                let ((c0, c1), dst, src) = (self.plane_cols(p, cols, g.width), target.get_mut(plane).ok_or_else(lr_pipeline_state_error)?.samples_mut(), output.planes[p].get::<T>());
                for at in (0..g.rows).map(|row| row * g.stride) {
                    let (d, s) = dst.get_mut(at + c0..at + c1).zip(src.get(at + c0..at + c1)).ok_or_else(lr_pipeline_state_error)?;
                    d.copy_from_slice(s);
                }
            }
            Ok(())
        };
    }
}

impl<T: ReconSample> OwnedFilterJob<T> {
    def_fns! {
        /// Cuts this stripe into up to `parts` column parts, queueing all but the first, which is returned.
        pub(crate) fn split(self, parts: usize, mut queue: impl FnMut(FilterUnit<T>)) -> FilterUnit<T> => {
            let parts = setup_ref(&self.setup).map_or(1, |s| s.split_parts(&self.window.1, parts));
            if parts < 2 { return FilterUnit::Whole(self); }
            let split = Arc::new(SplitFilterStripe { job: self, parts, ring: RwLock::new(None), landing: Mutex::new(Landing { claimed: None, pending: parts, failed: false }) });
            for part in 1..parts { queue(FilterUnit::Part(Arc::clone(&split), part)); }
            FilterUnit::Part(split, 0)
        };
    }
}

/// One claimable piece of loop-filter work: a whole stripe, or one column part of a split stripe.
#[expect(
    clippy::large_enum_variant,
    reason = "whole stripes are the common unit; boxing would allocate per stripe"
)]
pub(crate) enum FilterUnit<T: ReconSample> {
    Whole(OwnedFilterJob<T>),
    Part(Arc<SplitFilterStripe<T>>, usize),
}

impl<T: ReconSample> FilterUnit<T> {
    def_fns! {
        pub(crate) fn run(self, backend: SimdBackend) -> Result<()> => match self {
            Self::Whole(job) => job.run(backend),
            Self::Part(split, part) => split.run_part(backend, part),
        };
    }
}

impl<T: ReconSample> SplitFilterStripe<T> {
    def_fns! {
        fn run_part(&self, backend: SimdBackend, part: usize) -> Result<()> => {
            let setup = setup_ref(&self.job.setup)?;
            let cols = setup.part_cols(part, self.parts);
            match self.shared_ring(setup) {
                Ok(ring) => with_part_output(|output| {
                    let filtered = setup.filter_part(backend, self, &ring, cols, output);
                    let landed = self.complete(setup, filtered.is_ok().then_some((output, ring.stripe)), cols);
                    filtered.and(landed)
                }),
                Err(error) => self.complete(setup, None, cols).and(Err(error)),
            }
        };
        fn shared_ring(&self, setup: &OwnedFilterSetup<T>) -> Result<MappedRwLockReadGuard<'_, SharedRing<T>>> => {
            let ring = self.ring.upgradable_read();
            let ring = if ring.is_some() { RwLockUpgradableReadGuard::downgrade(ring) } else {
                let mut staged = RwLockUpgradableReadGuard::upgrade(ring);
                *staged = Some(self.stage_ring(setup)?);
                RwLockWriteGuard::downgrade(staged)
            };
            RwLockReadGuard::try_map(ring, Option::as_ref).map_err(|_| lr_pipeline_state_error())
        };
        fn stage_ring(&self, setup: &OwnedFilterSetup<T>) -> Result<SharedRing<T>> => {
            let mut landing = self.landing.lock();
            if landing.claimed.is_none() {
                let (_, lease, target) = setup.claim_direct_stripe(self.job.stripe)?;
                setup.validate_target(&target)?;
                landing.claimed = Some((lease, target));
            }
            let ((_, target), (fringes, plan)) = (landing.claimed.as_ref().ok_or_else(lr_pipeline_state_error)?, &self.job.window);
            let stripe = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|p| target.get(p).map(|t| StripMeta { width: t.width(), stride: t.stride(), frame_height: t.frame_height(), origin_y: t.origin_y(), rows: t.end_y() - t.origin_y() }));
            let (touched, mut planes, mut window) = (setup.touched_planes(plan, stripe), take_split_ring::<T>(), [StripMeta::default(); 3]);
            for (p, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                let (Some(t), Some(g)) = (target.get(plane).filter(|_| p == 0 || touched[p]), stripe[p]) else { continue; };
                let (win_start, win_end) = fringes.window_bounds(plane, g.origin_y, g.origin_y + g.rows);
                let buf = ensure_slice(&mut planes[p], (win_end - win_start) * g.stride, plane, "split stripe ring")?;
                stage_deblocked_rows(buf, (win_start, win_end), target_strip(t), plane, fringes, None)?;
                window[p] = StripMeta { origin_y: win_start, rows: win_end - win_start, ..g };
            }
            Ok(SharedRing { planes, window, stripe })
        };
        /// Lands a finished part's columns (none after a failure); the last part publishes the stripe unless one failed.
        fn complete(&self, setup: &OwnedFilterSetup<T>, output: Option<(&mut PartOutput, [Option<StripMeta>; 3])>, cols: Cols) -> Result<()> => {
            let mut landing = self.landing.lock();
            let Landing { claimed, pending, failed } = &mut *landing;
            let landed = match (output, claimed.as_mut()) {
                (Some((out, geom)), Some((_, target))) => if *failed { Ok(()) } else { setup.land_columns(target, out, geom, setup.touched_planes(&self.job.window.1, geom), cols) },
                (Some(_), None) => Err(lr_pipeline_state_error()),
                (None, _) => { *failed = true; Ok(()) }
            };
            *failed |= landed.is_err();
            *pending = pending.checked_sub(1).ok_or_else(lr_pipeline_state_error)?;
            let finished = (*pending == 0).then(|| (claimed.take(), *failed));
            drop(landing);
            if let Some((Some((lease, target)), false)) = finished { setup.submit_stripe(self.job.stripe, target, lease)?; }
            landed
        };
    }
}

impl<T: ReconSample> Drop for SplitFilterStripe<T> {
    fn drop(&mut self) {
        if let Some(ring) = self.ring.get_mut().take() {
            give_split_ring(ring.planes);
        }
        if let Ok(setup) = setup_ref(&self.job.setup) {
            setup.give_spare_planes(core::mem::take(&mut self.job.window.0).into_samples());
        }
    }
}

impl<T: ReconSample> SharedRing<T> {
    def_fns! {
        fn strips(&self) -> PlaneStrips<'_, T> => core::array::from_fn(|p| {
            let m = self.window[p];
            self.planes[p].get(..m.rows * m.stride).filter(|_| m.rows > 0).map(|samples| PlaneStrip { samples, width: m.width, stride: m.stride, frame_height: m.frame_height, origin_y: m.origin_y, rows: m.rows })
        });
    }
}
