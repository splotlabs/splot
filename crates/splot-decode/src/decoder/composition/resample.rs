// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded `pic-scale` plane adapter and plan cache for optional atlas resampling.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use pic_scale::{
    BufferStore, ImageSize, ImageStore, ImageStoreMut, PicScaleError, Resampling,
    ResamplingFunction, Scaler, ThreadingPolicy, WorkloadStrategy,
};
use splot_core::headers::atlas_segment::{AtlasMultistreamInfo, AtlasMultistreamSegment};

use super::render::{CanvasSample, plane_has_alpha_overlap};
use super::{
    AtlasCompositionError as E, AtlasResamplingFilter, BitDepth, DecodeLimitName, DecodeLimits,
    Geometry, Picture, PictureSamples, PlaneId, PlaneRef, Result, Storage, Workspace,
};

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b def_fns! { $($r)* } };
}
pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct PlanKey {
        pub filter: AtlasResamplingFilter, pub depth: BitDepth,
        pub src_w: u32, pub src_h: u32, pub dst_w: u32, pub dst_h: u32,
    }
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct PlanEstimate {
        pub retained_bytes: u64, pub transient_bytes: u64, pub scratch_samples: usize,
    }
    pub(super) struct CachedPlan { plan: PlanePlan, scratch_samples: usize, retained_bytes: u64 }
    #[derive(Default)]
    pub(super) struct PlanCache { entries: Vec<(PlanKey, CachedPlan)>, needed: Vec<PlanKey> }
}
pub_enums! {
    pub(super) enum PlanePlan { Eight(Arc<Resampling<u8, 1>>), Ten(Arc<Resampling<u16, 1>>) }
}
impl PlanKey {
    def_fns! { const fn new(filter: AtlasResamplingFilter, depth: BitDepth, src: (u32, u32), dst: (u32, u32)) -> Self => Self { filter, depth, src_w: src.0, src_h: src.1, dst_w: dst.0, dst_h: dst.1 }; }
}
impl PlanCache {
    def_fns! {
        pub(super) fn clear(&mut self) => { (self.entries, self.needed) = (Vec::new(), Vec::new()); };
        pub(super) fn retain_only(&mut self, needed: &[PlanKey]) => {
            if needed.is_empty() { self.entries = Vec::new(); return; }
            self.entries.retain(|(key, _)| needed.contains(key));
            if self.entries.capacity() > needed.len().saturating_mul(2).max(8) { self.entries.shrink_to(needed.len()); }
        };
        #[cfg(test)] pub(super) fn len(&self) -> usize => self.entries.len();
        #[cfg(test)] pub(super) fn ensure_for_test(&mut self, key: PlanKey) -> Result<()> => self.ensure(key).map(|_| ());
        pub(super) fn get(&self, key: &PlanKey) -> Option<&CachedPlan> => self.entries.iter().find_map(|(k, v)| (k == key).then_some(v));
        fn ensure(&mut self, key: PlanKey) -> Result<&CachedPlan> => {
            if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) { return Ok(&self.entries[pos].1); }
            let built = build_plan(key)?;
            if self.entries.len() == self.entries.capacity() { self.entries.try_reserve(8).map_err(|_| E::Allocation)?; }
            self.entries.push((key, built));
            Ok(&self.entries[self.entries.len() - 1].1)
        };
    }
}
pub(super) trait ResampleSample: CanvasSample {
    const DEPTH: BitDepth;
    fn execute_plan(
        cached: &CachedPlan,
        source: &ImageStore<'_, Self, 1>,
        dest: &mut ImageStoreMut<'_, Self, 1>,
        scratch: &mut Storage,
    ) -> Result<()>;
    fn storage_slice(storage: &mut Storage, len: usize) -> Result<&mut [Self]>;
}
macro_rules! impl_resample_sample {
    ($($ty:ty => $depth:expr, $variant:ident, $scratch:ident;)+) => {$(
        impl ResampleSample for $ty {
            const DEPTH: BitDepth = $depth;
            fn execute_plan(cached: &CachedPlan, source: &ImageStore<'_, Self, 1>, dest: &mut ImageStoreMut<'_, Self, 1>, scratch: &mut Storage) -> Result<()> {
                let PlanePlan::$variant(plan) = &cached.plan else { return Err(E::IncompatibleFormat); };
                plan.resample_with_scratch(source, dest, scratch.$scratch(cached.scratch_samples)?).map_err(|err| map_pic_scale_error(&err))
            }
            fn storage_slice(storage: &mut Storage, len: usize) -> Result<&mut [Self]> { storage.$scratch(len) }
        }
    )+};
}
impl_resample_sample! { u8 => BitDepth::Eight, Eight, eight; u16 => BitDepth::Ten, Ten, ten; }

macro_rules! match_radius {
    ($fn:expr; $($($v:ident)|+ => $r:literal,)+ _ => $d:literal) => {
        match $fn { $($(ResamplingFunction::$v)|+ => $r,)+ _ => $d }
    };
}
def_fns! {
    fn map_pic_scale_error(error: &PicScaleError) -> E => match error {
        PicScaleError::OutOfMemory(_) | PicScaleError::SourceImageIsTooLarge | PicScaleError::DestinationImageIsTooLarge => E::Allocation,
        _ => E::InvalidLayout,
    };
    fn inv[T](val: Option<T>) -> Result<T> => val.ok_or(E::InvalidLayout);
    fn u32_dim(val: usize) -> Result<u32> => u32::try_from(val).map_err(|_| E::InvalidLayout);
    fn try_sum(vals: &[u64]) -> Result<u64> => inv(vals.iter().try_fold(0u64, |acc, &item| acc.checked_add(item)));
    fn area_u64(width: u32, height: u32) -> Result<u64> => inv(u64::from(width).checked_mul(u64::from(height)));
    fn pair_bytes(eight: u64, ten: u64) -> Result<u64> => inv(ten.checked_mul(2).and_then(|val| val.checked_add(eight)));
    fn bump_slot[T: Ord](arr: &mut [T; 2], depth: BitDepth, val: T) => { let slot = &mut arr[usize::from(depth == BitDepth::Ten)]; if val > *slot { *slot = val; } };
    fn axis_plan_bytes(in_len: u32, out_len: u32, radius: u64) -> Result<(u64, u64)> => {
        if in_len == out_len { return Ok((0, 0)); }
        if in_len == 0 || out_len == 0 { return Err(E::InvalidLayout); }
        let sup = inv(2u64.checked_mul(radius).and_then(|val| val.checked_mul(u64::from(in_len))))?;
        let kern = inv(sup.div_ceil(u64::from(out_len)).max(2 * radius).checked_add(1))?;
        let out = u64::from(out_len);
        let cost = |mul: u64, extra: u64| inv(kern.checked_mul(mul).and_then(|val| val.checked_add(16)).and_then(|val| out.checked_mul(val)).and_then(|val| val.checked_add(extra)));
        Ok((cost(2, 512)?, cost(4, kern.saturating_mul(16).saturating_add(1024))?))
    };
    fn estimated_kernel_radius(function: ResamplingFunction) -> u64 => match_radius! { function;
        Nearest => 0, Bilinear | Hamming | Bartlett | EwaHanning => 1,
        Cubic | MitchellNetravalli | CatmullRom | Lanczos2 | Hermite | BSpline | Bicubic
            | Hanning | Welch | Quadric | EwaQuadric | Gaussian | Sphinx | Robidoux | EwaRobidoux
            | RobidouxSharp | EwaRobidouxSharp | Spline16 | Kaiser | BartlettHann | Box | Area
            | Bohman | Lanczos2Jinc | Blackman | EwaBlackman | Lagrange2 | EwaMitchellNetravalli
            | EwaCatmullRom => 2,
        Lanczos3 | Hann | Lanczos3Jinc | EwaLanczos3 | Ginseng | EwaGinseng | EwaLanczosSharp
            | Lagrange3 | Spline36 => 3,
        Lanczos4 | Lanczos4Jinc | EwaLanczos4Sharpest | EwaLanczosSoft | HaasnSoft | Spline64 => 4,
        Lanczos5 | Lanczos5Jinc => 5, _ => 6
    };
    pub(super) fn estimate_plan(key: PlanKey) -> Result<PlanEstimate> => {
        let radius = estimated_kernel_radius(key.filter.function());
        if (key.src_w == key.dst_w && key.src_h == key.dst_h) || radius == 0 { return Ok(PlanEstimate::default()); }
        let (rv, tv) = axis_plan_bytes(key.src_h, key.dst_h, radius)?;
        let (rh, th) = axis_plan_bytes(key.src_w, key.dst_w, radius)?;
        let scratch_samples = if key.src_w != key.dst_w && key.src_h != key.dst_h {
            let rows = if key.dst_h >= 4 { 4u64 } else { 1u64 };
            usize::try_from(inv(u64::from(key.src_w).checked_mul(rows))?).map_err(|_| E::InvalidLayout)?
        } else { 0 };
        Ok(PlanEstimate { retained_bytes: try_sum(&[rv, rh, 512])?, transient_bytes: tv.max(th), scratch_samples })
    };
    fn build_plan(key: PlanKey) -> Result<CachedPlan> => {
        if key.filter.is_nearest() { return Err(E::InvalidLayout); }
        let mut scaler = Scaler::new(key.filter.function());
        scaler.set_workload_strategy(WorkloadStrategy::PreferQuality);
        scaler.set_threading_policy(ThreadingPolicy::Single);
        let src = ImageSize::new(key.src_w as usize, key.src_h as usize);
        let dst = ImageSize::new(key.dst_w as usize, key.dst_h as usize);
        let est = estimate_plan(key)?;
        let (plan, scratch_samples) = match key.depth {
            BitDepth::Eight => { let built = scaler.plan_planar_resampling(src, dst).map_err(|err| map_pic_scale_error(&err))?; let sc = built.scratch_size(); (PlanePlan::Eight(built), sc) }
            BitDepth::Ten => { let built = scaler.plan_planar_resampling16(src, dst, 10).map_err(|err| map_pic_scale_error(&err))?; let sc = built.scratch_size(); (PlanePlan::Ten(built), sc) }
        };
        Ok(CachedPlan { plan, scratch_samples, retained_bytes: est.retained_bytes })
    };
    fn visible_dims(samples: PictureSamples<'_>) -> Result<(u32, u32, BitDepth)> => {
        let (rect, depth) = match samples { PictureSamples::Eight(pl) => (pl.visible_rect(), BitDepth::Eight), PictureSamples::Ten(pl) => (pl.visible_rect(), BitDepth::Ten) };
        let (width, height) = (u32_dim(rect.width())?, u32_dim(rect.height())?);
        if width == 0 || height == 0 { return Err(E::InvalidLayout); }
        Ok((width, height, depth))
    };
    fn push_unique_key(list: &mut Vec<PlanKey>, key: PlanKey) -> Result<()> => {
        if !list.contains(&key) {
            if list.len() == list.capacity() { list.try_reserve(8).map_err(|_| E::Allocation)?; }
            list.push(key);
        }
        Ok(())
    };
    #[expect(clippy::too_many_arguments, reason = "preflight planning validates limits and shrinks retained workspace buffers before plan builds")]
    pub(super) fn prepare_filtered(ws: &mut Workspace, mask_bytes: usize, filter: AtlasResamplingFilter, info: &AtlasMultistreamInfo, frames: &[Option<&Picture>; 31], geometry: Geometry, base_bytes: u64, limits: DecodeLimits) -> Result<()> => {
        let mut needed = std::mem::take(&mut ws.plans.needed);
        needed.clear();
        let (mut max_temp, mut alpha_planes) = (0u64, [0u64; 2]);
        let mut pending_alpha: Option<(&AtlasMultistreamSegment, PictureSamples<'_>)> = None;
        for seg in &info.segments {
            let pic = frames.get(usize::from(seg.input_stream_id)).copied().flatten().ok_or(E::MissingPicture(seg.input_stream_id))?;
            if seg.alpha_segment_flag { pending_alpha = Some((seg, pic.plane(PlaneId::Y).ok_or(E::IncompatibleFormat)?)); continue; }
            let mut alpha_used = false;
            for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let ext = geometry.plane_extent(seg, id);
                if ext.is_empty() { continue; }
                let (sw, sh, depth) = visible_dims(pic.plane(id).ok_or(E::IncompatibleFormat)?)?;
                if depth != geometry.depth { return Err(E::IncompatibleFormat); }
                let overlap = pending_alpha.is_some_and(|(mask, _)| plane_has_alpha_overlap(seg, mask, ext));
                alpha_used |= overlap;
                if sw != ext.full_w || sh != ext.full_h {
                    push_unique_key(&mut needed, PlanKey::new(filter, depth, (sw, sh), (ext.full_w, ext.full_h)))?;
                    if ext.needs_temp(overlap) { max_temp = max_temp.max(area_u64(ext.full_w, ext.full_h)?); }
                }
            }
            if alpha_used && let Some((mask, alpha_samples)) = pending_alpha {
                let (aw, ah, ad) = visible_dims(alpha_samples)?;
                if aw != mask.width || ah != mask.height {
                    push_unique_key(&mut needed, PlanKey::new(filter, ad, (aw, ah), (mask.width, mask.height)))?;
                    bump_slot(&mut alpha_planes, ad, area_u64(mask.width, mask.height)?);
                }
            }
            pending_alpha = None;
        }
        ws.plans.retain_only(&needed);
        let (mut ret_bytes, mut max_trans, mut has_missing, mut scratch) = (0u64, 0u64, false, [0usize; 2]);
        for &key in &needed {
            let (ret, samples) = if let Some(cached) = ws.plans.get(&key) { (cached.retained_bytes, cached.scratch_samples) } else {
                let est = estimate_plan(key)?; max_trans = max_trans.max(est.transient_bytes); has_missing = true; (est.retained_bytes, est.scratch_samples)
            };
            ret_bytes = inv(ret_bytes.checked_add(ret))?;
            bump_slot(&mut scratch, key.depth, samples);
        }
        let temp_bytes = inv(max_temp.checked_mul(if geometry.depth == BitDepth::Eight { 1 } else { 2 }))?;
        let alpha_bytes = pair_bytes(alpha_planes[0], alpha_planes[1])?;
        let to_usize = |val: u64| usize::try_from(val).map_err(|_| E::InvalidLayout);
        let (a8, a10, temp_cap) = (to_usize(alpha_planes[0])?, to_usize(alpha_planes[1])?, to_usize(max_temp)?);
        let (t8, t10) = if geometry.depth == BitDepth::Eight { (temp_cap, 0) } else { (0, temp_cap) };
        let fixed = [ret_bytes, temp_bytes, alpha_bytes];
        let check_and_shrink = |sc: [usize; 2], trans: u64, ws: &mut Workspace| -> Result<()> {
            let sc_bytes = pair_bytes(sc[0] as u64, sc[1] as u64)?;
            let total = try_sum(&[base_bytes, fixed[0], fixed[1], fixed[2], sc_bytes, trans])?;
            limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, total)?;
            ws.plane_temp.shrink_to(t8, t10);
            ws.alpha_plane.shrink_to(a8, a10);
            ws.scale_scratch.shrink_to(sc[0], sc[1]);
            let used = [ws.canvas.capacity_bytes() as u64, mask_bytes as u64, fixed[0], fixed[1], fixed[2], sc_bytes, trans].into_iter().fold(0u64, u64::saturating_add);
            if !limits.max_decoded_frame_bytes().allows(used) { ws.canvas.clear(); }
            Ok(())
        };
        let result = (|| -> Result<()> {
            check_and_shrink(scratch, max_trans, ws)?;
            if !has_missing { return Ok(()); }
            let prior = ws.plans.entries.len();
            for &key in &needed {
                if ws.plans.get(&key).is_none() {
                    match ws.plans.ensure(key) {
                        Ok(cached) => bump_slot(&mut scratch, key.depth, cached.scratch_samples),
                        Err(err) => { ws.plans.entries.truncate(prior); return Err(err); }
                    }
                }
            }
            if let Err(err) = check_and_shrink(scratch, 0, ws) { ws.plans.entries.truncate(prior); return Err(err); }
            Ok(())
        })();
        ws.plans.needed = needed;
        result
    };
    fn checked_strided_range(x0: usize, y0: usize, width: usize, height: usize, stride: usize) -> Result<Range<usize>> => {
        if width == 0 || height == 0 || stride < width || x0.checked_add(width).is_none_or(|end| end > stride) { return Err(E::InvalidLayout); }
        let start = inv(y0.checked_mul(stride).and_then(|val| val.checked_add(x0)))?;
        let span = inv(height.checked_sub(1).and_then(|rem| rem.checked_mul(stride)).and_then(|val| val.checked_add(width)))?;
        Ok(start..inv(start.checked_add(span))?)
    };
    #[expect(clippy::too_many_arguments, reason = "borrowed plane resampling takes cached plan, geometry, stride, and scratch")]
    pub(super) fn resample_plane[T: ResampleSample](cache: &PlanCache, filter: AtlasResamplingFilter, source: PlaneRef<'_, T>, dest: &mut [T], x0: usize, y0: usize, full_width: u32, full_height: u32, dest_stride: usize, scratch: &mut Storage) -> Result<()> => {
        let (rect, src_stride) = (source.visible_rect(), source.stride_samples());
        let cached = inv(cache.get(&PlanKey::new(filter, T::DEPTH, (u32_dim(rect.width())?, u32_dim(rect.height())?), (full_width, full_height))))?;
        let src_slice = inv(source.samples().get(checked_strided_range(rect.x(), rect.y(), rect.width(), rect.height(), src_stride)?))?;
        let (dst_w, dst_h) = (full_width as usize, full_height as usize);
        let dst_slice = inv(dest.get_mut(checked_strided_range(x0, y0, dst_w, dst_h, dest_stride)?))?;
        let bit_depth = usize::from(T::DEPTH.bits());
        let src = ImageStore { buffer: Cow::Borrowed(src_slice), channels: 1, width: rect.width(), height: rect.height(), stride: src_stride, bit_depth };
        let mut dst = ImageStoreMut { buffer: BufferStore::Borrowed(dst_slice), channels: 1, width: dst_w, height: dst_h, stride: dest_stride, bit_depth };
        T::execute_plan(cached, &src, &mut dst, scratch)
    };
}
