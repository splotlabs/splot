// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded `pic-scale` plane adapter and plan cache for optional atlas resampling.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use pic_scale::{
    BufferStore, ImageSize, ImageStore, ImageStoreMut, PicScaleError, Resampling,
    ResamplingFunction, Scaler, ThreadingPolicy, WorkloadStrategy,
};
use splot_core::headers::atlas_segment::{AtlasMultistreamInfo, AtlasMultistreamSegment};

use super::render::{CanvasSample, plane_has_alpha_overlap};
use super::{
    AtlasCompositionError, AtlasResamplingFilter, BitDepth, DecodeLimitName, DecodeLimits,
    Geometry, Picture, PictureSamples, PlaneId, PlaneRef, Result, Storage, overwrite_buffer,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct PlanKey {
    pub filter: AtlasResamplingFilter,
    pub depth: BitDepth,
    pub src_w: u32,
    pub src_h: u32,
    pub dst_w: u32,
    pub dst_h: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PlanEstimate {
    pub retained_bytes: u64,
    pub transient_bytes: u64,
    pub scratch_samples: usize,
}

pub(super) enum PlanePlan {
    Eight(Arc<Resampling<u8, 1>>),
    Ten(Arc<Resampling<u16, 1>>),
}

pub(super) struct CachedPlan {
    plan: PlanePlan,
    scratch_samples: usize,
    retained_bytes: u64,
}

#[derive(Default)]
pub(super) struct PlanCache {
    entries: HashMap<PlanKey, CachedPlan>,
    needed: Vec<PlanKey>,
    missing: Vec<PlanKey>,
}

impl PlanCache {
    pub(super) fn clear(&mut self) {
        self.entries = HashMap::new();
        self.needed = Vec::new();
        self.missing = Vec::new();
    }

    pub(super) fn retain_only(&mut self, needed: &[PlanKey]) {
        if needed.is_empty() {
            self.entries = HashMap::new();
            return;
        }
        self.entries.retain(|key, _| needed.contains(key));
        let bound = needed.len().saturating_mul(2).max(8);
        if self.entries.capacity() > bound {
            self.entries.shrink_to(needed.len());
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn ensure_for_test(&mut self, key: PlanKey) -> Result<()> {
        let _ = self.ensure(key)?;
        Ok(())
    }

    pub(super) fn get(&self, key: &PlanKey) -> Option<&CachedPlan> {
        self.entries.get(key)
    }

    fn ensure(&mut self, key: PlanKey) -> Result<&CachedPlan> {
        match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::hash_map::Entry::Vacant(entry) => Ok(entry.insert(build_plan(key)?)),
        }
    }
}

#[derive(Default)]
pub(super) struct ScratchBuffers {
    eight: Vec<u8>,
    ten: Vec<u16>,
}

impl ScratchBuffers {
    pub(super) fn clear(&mut self) {
        self.eight = Vec::new();
        self.ten = Vec::new();
    }

    #[cfg(test)]
    pub(super) fn capacity_bytes(&self) -> usize {
        self.eight.capacity() + self.ten.capacity() * 2
    }

    pub(super) fn shrink_to(&mut self, max_eight: usize, max_ten: usize) {
        if self.eight.capacity() > max_eight {
            self.eight = Vec::new();
        }
        if self.ten.capacity() > max_ten {
            self.ten = Vec::new();
        }
    }

    pub(super) fn eight(&mut self, len: usize) -> Result<&mut [u8]> {
        overwrite_buffer(&mut self.eight, len)
    }

    pub(super) fn ten(&mut self, len: usize) -> Result<&mut [u16]> {
        overwrite_buffer(&mut self.ten, len)
    }
}

pub(super) struct FilteredWorkspace<'a> {
    pub canvas: &'a mut Storage,
    pub plane_temp: &'a mut Storage,
    pub alpha_plane: &'a mut ScratchBuffers,
    pub scale_scratch: &'a mut ScratchBuffers,
    pub mask_bytes: usize,
}

pub(super) trait ResampleSample: CanvasSample {
    const DEPTH: BitDepth;

    fn execute_plan(
        cached: &CachedPlan,
        source: &ImageStore<'_, Self, 1>,
        dest: &mut ImageStoreMut<'_, Self, 1>,
        scratch: &mut ScratchBuffers,
    ) -> Result<()>;

    fn temp_slice(storage: &mut Storage, len: usize) -> Result<&mut [Self]>;
}

impl ResampleSample for u8 {
    const DEPTH: BitDepth = BitDepth::Eight;

    fn execute_plan(
        cached: &CachedPlan,
        source: &ImageStore<'_, Self, 1>,
        dest: &mut ImageStoreMut<'_, Self, 1>,
        scratch: &mut ScratchBuffers,
    ) -> Result<()> {
        let PlanePlan::Eight(plan) = &cached.plan else {
            return Err(AtlasCompositionError::IncompatibleFormat);
        };
        let work = scratch.eight(cached.scratch_samples)?;
        plan.resample_with_scratch(source, dest, work)
            .map_err(|error| map_pic_scale_error(&error))
    }

    fn temp_slice(storage: &mut Storage, len: usize) -> Result<&mut [Self]> {
        storage.eight(len)
    }
}

impl ResampleSample for u16 {
    const DEPTH: BitDepth = BitDepth::Ten;

    fn execute_plan(
        cached: &CachedPlan,
        source: &ImageStore<'_, Self, 1>,
        dest: &mut ImageStoreMut<'_, Self, 1>,
        scratch: &mut ScratchBuffers,
    ) -> Result<()> {
        let PlanePlan::Ten(plan) = &cached.plan else {
            return Err(AtlasCompositionError::IncompatibleFormat);
        };
        let work = scratch.ten(cached.scratch_samples)?;
        plan.resample_with_scratch(source, dest, work)
            .map_err(|error| map_pic_scale_error(&error))
    }

    fn temp_slice(storage: &mut Storage, len: usize) -> Result<&mut [Self]> {
        storage.ten(len)
    }
}

fn map_pic_scale_error(error: &PicScaleError) -> AtlasCompositionError {
    match error {
        PicScaleError::OutOfMemory(_)
        | PicScaleError::SourceImageIsTooLarge
        | PicScaleError::DestinationImageIsTooLarge => AtlasCompositionError::Allocation,
        _ => AtlasCompositionError::InvalidLayout,
    }
}

fn axis_plan_bytes(in_len: u32, out_len: u32, radius: u64) -> Result<(u64, u64)> {
    if in_len == out_len {
        return Ok((0, 0));
    }
    if in_len == 0 || out_len == 0 {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    let support = 2u64
        .checked_mul(radius)
        .and_then(|v| v.checked_mul(u64::from(in_len)))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let kernel = support
        .div_ceil(u64::from(out_len))
        .max(2 * radius)
        .checked_add(1)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let out = u64::from(out_len);
    // Account for retained Q15 i16 weights + FilterBounds plus transient f32/f64 planning arrays.
    let retained = kernel
        .checked_mul(2)
        .and_then(|v| v.checked_add(16))
        .and_then(|v| out.checked_mul(v))
        .and_then(|v| v.checked_add(512))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let transient = kernel
        .checked_mul(4)
        .and_then(|v| v.checked_add(16))
        .and_then(|v| out.checked_mul(v))
        .and_then(|v| v.checked_add(kernel.saturating_mul(16)))
        .and_then(|v| v.checked_add(1024))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    Ok((retained, transient))
}

fn estimated_kernel_radius(function: ResamplingFunction) -> u64 {
    match function {
        ResamplingFunction::Nearest => 0,
        ResamplingFunction::Bilinear
        | ResamplingFunction::Hamming
        | ResamplingFunction::Bartlett
        | ResamplingFunction::EwaHanning => 1,
        ResamplingFunction::Cubic
        | ResamplingFunction::MitchellNetravalli
        | ResamplingFunction::CatmullRom
        | ResamplingFunction::Lanczos2
        | ResamplingFunction::Hermite
        | ResamplingFunction::BSpline
        | ResamplingFunction::Bicubic
        | ResamplingFunction::Hanning
        | ResamplingFunction::Welch
        | ResamplingFunction::Quadric
        | ResamplingFunction::EwaQuadric
        | ResamplingFunction::Gaussian
        | ResamplingFunction::Sphinx
        | ResamplingFunction::Robidoux
        | ResamplingFunction::EwaRobidoux
        | ResamplingFunction::RobidouxSharp
        | ResamplingFunction::EwaRobidouxSharp
        | ResamplingFunction::Spline16
        | ResamplingFunction::Kaiser
        | ResamplingFunction::BartlettHann
        | ResamplingFunction::Box
        | ResamplingFunction::Area
        | ResamplingFunction::Bohman
        | ResamplingFunction::Lanczos2Jinc
        | ResamplingFunction::Blackman
        | ResamplingFunction::EwaBlackman
        | ResamplingFunction::Lagrange2
        | ResamplingFunction::EwaMitchellNetravalli
        | ResamplingFunction::EwaCatmullRom => 2,
        ResamplingFunction::Lanczos3
        | ResamplingFunction::Hann
        | ResamplingFunction::Lanczos3Jinc
        | ResamplingFunction::EwaLanczos3
        | ResamplingFunction::Ginseng
        | ResamplingFunction::EwaGinseng
        | ResamplingFunction::EwaLanczosSharp
        | ResamplingFunction::Lagrange3 => 3,
        ResamplingFunction::Lanczos4
        | ResamplingFunction::Lanczos4Jinc
        | ResamplingFunction::EwaLanczos4Sharpest
        | ResamplingFunction::EwaLanczosSoft
        | ResamplingFunction::HaasnSoft
        | ResamplingFunction::Spline36 => 4,
        ResamplingFunction::Lanczos5 | ResamplingFunction::Lanczos5Jinc => 5,
        _ => 6,
    }
}

pub(super) fn estimate_plan(key: PlanKey) -> Result<PlanEstimate> {
    if key.src_w == key.dst_w && key.src_h == key.dst_h {
        return Ok(PlanEstimate::default());
    }
    let radius = estimated_kernel_radius(key.filter.function());
    if radius == 0 {
        return Ok(PlanEstimate::default());
    }
    let (rv, tv) = axis_plan_bytes(key.src_h, key.dst_h, radius)?;
    let (rh, th) = axis_plan_bytes(key.src_w, key.dst_w, radius)?;
    let retained_bytes = rv
        .checked_add(rh)
        .and_then(|v| v.checked_add(512))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let transient_bytes = tv.max(th);
    let scratch_samples = if key.src_w != key.dst_w && key.src_h != key.dst_h {
        let rows = if key.dst_h >= 4 { 4u64 } else { 1u64 };
        let count = u64::from(key.src_w)
            .checked_mul(rows)
            .ok_or(AtlasCompositionError::InvalidLayout)?;
        usize::try_from(count).map_err(|_| AtlasCompositionError::InvalidLayout)?
    } else {
        0
    };
    Ok(PlanEstimate {
        retained_bytes,
        transient_bytes,
        scratch_samples,
    })
}

fn build_plan(key: PlanKey) -> Result<CachedPlan> {
    if key.filter.is_nearest() {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    let mut scaler = Scaler::new(key.filter.function());
    scaler.set_workload_strategy(WorkloadStrategy::PreferQuality);
    scaler.set_threading_policy(ThreadingPolicy::Single);
    let src = ImageSize::new(key.src_w as usize, key.src_h as usize);
    let dst = ImageSize::new(key.dst_w as usize, key.dst_h as usize);
    let estimate = estimate_plan(key)?;
    let (plan, scratch_samples) = match key.depth {
        BitDepth::Eight => {
            let built = scaler
                .plan_planar_resampling(src, dst)
                .map_err(|error| map_pic_scale_error(&error))?;
            let scratch = built.scratch_size();
            (PlanePlan::Eight(built), scratch)
        }
        BitDepth::Ten => {
            let built = scaler
                .plan_planar_resampling16(src, dst, 10)
                .map_err(|error| map_pic_scale_error(&error))?;
            let scratch = built.scratch_size();
            (PlanePlan::Ten(built), scratch)
        }
    };
    Ok(CachedPlan {
        plan,
        scratch_samples,
        retained_bytes: estimate.retained_bytes,
    })
}

fn visible_dims(samples: PictureSamples<'_>) -> Result<(u32, u32, BitDepth)> {
    let (rect, depth) = match samples {
        PictureSamples::Eight(p) => (p.visible_rect(), BitDepth::Eight),
        PictureSamples::Ten(p) => (p.visible_rect(), BitDepth::Ten),
    };
    let w = u32::try_from(rect.width()).map_err(|_| AtlasCompositionError::InvalidLayout)?;
    let h = u32::try_from(rect.height()).map_err(|_| AtlasCompositionError::InvalidLayout)?;
    if w == 0 || h == 0 {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    Ok((w, h, depth))
}

#[expect(
    clippy::too_many_arguments,
    reason = "preflight planning validates limits and shrinks retained workspace buffers before plan builds"
)]
pub(super) fn prepare_filtered(
    cache: &mut PlanCache,
    workspace: &mut FilteredWorkspace<'_>,
    filter: AtlasResamplingFilter,
    info: &AtlasMultistreamInfo,
    frames: &[Option<&Picture>; 31],
    geometry: Geometry,
    base_bytes: u64,
    limits: DecodeLimits,
) -> Result<()> {
    let mut needed = std::mem::take(&mut cache.needed);
    needed.clear();
    let mut max_temp_texture_samples = 0u64;
    let mut alpha_plane_eight = 0u64;
    let mut alpha_plane_ten = 0u64;
    let mut pending_alpha: Option<(&AtlasMultistreamSegment, PictureSamples<'_>)> = None;

    let push_unique = |list: &mut Vec<PlanKey>, key: PlanKey| -> Result<()> {
        if !list.contains(&key) {
            if list.len() == list.capacity() {
                list.try_reserve(8)
                    .map_err(|_| AtlasCompositionError::Allocation)?;
            }
            list.push(key);
        }
        Ok(())
    };

    for segment in &info.segments {
        let picture = frames
            .get(usize::from(segment.input_stream_id))
            .copied()
            .flatten()
            .ok_or(AtlasCompositionError::MissingPicture(
                segment.input_stream_id,
            ))?;
        if segment.alpha_segment_flag {
            pending_alpha = Some((
                segment,
                picture
                    .plane(PlaneId::Y)
                    .ok_or(AtlasCompositionError::IncompatibleFormat)?,
            ));
            continue;
        }
        let mut alpha_used = false;
        for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let sx = if id == PlaneId::Y {
                0
            } else {
                geometry.format.subsampling_x()
            };
            let sy = if id == PlaneId::Y {
                0
            } else {
                geometry.format.subsampling_y()
            };
            let vis_w = segment
                .width
                .min(geometry.size[0].saturating_sub(segment.top_left_pos_x))
                >> sx;
            let vis_h = segment
                .height
                .min(geometry.size[1].saturating_sub(segment.top_left_pos_y))
                >> sy;
            if vis_w == 0 || vis_h == 0 {
                continue;
            }
            let full_w = segment.width >> sx;
            let full_h = segment.height >> sy;
            let source = picture
                .plane(id)
                .ok_or(AtlasCompositionError::IncompatibleFormat)?;
            let (src_w, src_h, depth) = visible_dims(source)?;
            if depth != geometry.depth {
                return Err(AtlasCompositionError::IncompatibleFormat);
            }
            let has_overlap = pending_alpha.is_some_and(|(mask, _)| {
                plane_has_alpha_overlap(segment, mask, vis_w, vis_h, sx, sy)
            });
            alpha_used |= has_overlap;
            if src_w != full_w || src_h != full_h {
                push_unique(
                    &mut needed,
                    PlanKey {
                        filter,
                        depth,
                        src_w,
                        src_h,
                        dst_w: full_w,
                        dst_h: full_h,
                    },
                )?;
                if vis_w < full_w || vis_h < full_h || has_overlap {
                    let area = u64::from(full_w)
                        .checked_mul(u64::from(full_h))
                        .ok_or(AtlasCompositionError::InvalidLayout)?;
                    max_temp_texture_samples = max_temp_texture_samples.max(area);
                }
            }
        }
        if alpha_used && let Some((mask, alpha_samples)) = pending_alpha {
            let (aw, ah, adepth) = visible_dims(alpha_samples)?;
            if aw != mask.width || ah != mask.height {
                push_unique(
                    &mut needed,
                    PlanKey {
                        filter,
                        depth: adepth,
                        src_w: aw,
                        src_h: ah,
                        dst_w: mask.width,
                        dst_h: mask.height,
                    },
                )?;
                let area = u64::from(mask.width)
                    .checked_mul(u64::from(mask.height))
                    .ok_or(AtlasCompositionError::InvalidLayout)?;
                match adepth {
                    BitDepth::Eight => alpha_plane_eight = alpha_plane_eight.max(area),
                    BitDepth::Ten => alpha_plane_ten = alpha_plane_ten.max(area),
                }
            }
        }
        pending_alpha = None;
    }

    // Release stale plans before budgeting and building replacements so old/new plans never overlap.
    cache.retain_only(&needed);

    let mut retained_plan_bytes = 0u64;
    let mut max_missing_transient = 0u64;
    let mut scratch_eight = 0usize;
    let mut scratch_ten = 0usize;
    let mut missing = std::mem::take(&mut cache.missing);
    missing.clear();

    for &key in &needed {
        if let Some(cached) = cache.get(&key) {
            retained_plan_bytes = retained_plan_bytes
                .checked_add(cached.retained_bytes)
                .ok_or(AtlasCompositionError::InvalidLayout)?;
            match key.depth {
                BitDepth::Eight => scratch_eight = scratch_eight.max(cached.scratch_samples),
                BitDepth::Ten => scratch_ten = scratch_ten.max(cached.scratch_samples),
            }
        } else {
            let estimate = estimate_plan(key)?;
            retained_plan_bytes = retained_plan_bytes
                .checked_add(estimate.retained_bytes)
                .ok_or(AtlasCompositionError::InvalidLayout)?;
            max_missing_transient = max_missing_transient.max(estimate.transient_bytes);
            match key.depth {
                BitDepth::Eight => scratch_eight = scratch_eight.max(estimate.scratch_samples),
                BitDepth::Ten => scratch_ten = scratch_ten.max(estimate.scratch_samples),
            }
            if missing.len() == missing.capacity() {
                missing
                    .try_reserve(8)
                    .map_err(|_| AtlasCompositionError::Allocation)?;
            }
            missing.push(key);
        }
    }

    let sample_bytes = if geometry.depth == BitDepth::Eight {
        1u64
    } else {
        2u64
    };
    let temp_texture_bytes = max_temp_texture_samples
        .checked_mul(sample_bytes)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let alpha_plane_bytes = alpha_plane_ten
        .checked_mul(2)
        .and_then(|v| v.checked_add(alpha_plane_eight))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let check_total = |s8: usize, s10: usize, transient: u64| -> Result<()> {
        let scratch_bytes = (s10 as u64)
            .checked_mul(2)
            .and_then(|v| v.checked_add(s8 as u64))
            .ok_or(AtlasCompositionError::InvalidLayout)?;
        let total = base_bytes
            .checked_add(temp_texture_bytes)
            .and_then(|v| v.checked_add(alpha_plane_bytes))
            .and_then(|v| v.checked_add(scratch_bytes))
            .and_then(|v| v.checked_add(retained_plan_bytes))
            .and_then(|v| v.checked_add(transient))
            .ok_or(AtlasCompositionError::InvalidLayout)?;
        limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, total)?;
        Ok(())
    };

    let alpha_eight_cap =
        usize::try_from(alpha_plane_eight).map_err(|_| AtlasCompositionError::InvalidLayout)?;
    let alpha_ten_cap =
        usize::try_from(alpha_plane_ten).map_err(|_| AtlasCompositionError::InvalidLayout)?;
    let _ = usize::try_from(max_temp_texture_samples)
        .map_err(|_| AtlasCompositionError::InvalidLayout)?;

    let shrink_workspace = |s8: usize, s10: usize, ws: &mut FilteredWorkspace<'_>| {
        if (ws.plane_temp.capacity_bytes() as u64) > temp_texture_bytes {
            *ws.plane_temp = Storage::default();
        }
        ws.alpha_plane.shrink_to(alpha_eight_cap, alpha_ten_cap);
        ws.scale_scratch.shrink_to(s8, s10);
        let scratch_bytes = (s10 as u64).saturating_mul(2).saturating_add(s8 as u64);
        let planned_extra = retained_plan_bytes
            .saturating_add(temp_texture_bytes)
            .saturating_add(alpha_plane_bytes)
            .saturating_add(scratch_bytes);
        if !limits.max_decoded_frame_bytes().allows(
            (ws.canvas.capacity_bytes() as u64)
                .saturating_add(ws.mask_bytes as u64)
                .saturating_add(planned_extra),
        ) {
            *ws.canvas = Storage::default();
        }
    };

    let result = (|| -> Result<()> {
        check_total(scratch_eight, scratch_ten, max_missing_transient)?;
        shrink_workspace(scratch_eight, scratch_ten, workspace);

        let mut built_count = 0usize;
        for &key in &missing {
            match cache.ensure(key) {
                Ok(cached) => {
                    built_count += 1;
                    match key.depth {
                        BitDepth::Eight => {
                            scratch_eight = scratch_eight.max(cached.scratch_samples);
                        }
                        BitDepth::Ten => scratch_ten = scratch_ten.max(cached.scratch_samples),
                    }
                }
                Err(error) => {
                    for &inserted in &missing[..built_count] {
                        cache.entries.remove(&inserted);
                    }
                    return Err(error);
                }
            }
        }
        if let Err(error) = check_total(scratch_eight, scratch_ten, 0) {
            for &inserted in &missing[..built_count] {
                cache.entries.remove(&inserted);
            }
            return Err(error);
        }
        shrink_workspace(scratch_eight, scratch_ten, workspace);
        Ok(())
    })();

    cache.needed = needed;
    cache.missing = missing;
    result
}

pub(super) fn visible_source_store<T: ResampleSample>(
    plane: PlaneRef<'_, T>,
) -> Result<ImageStore<'_, T, 1>> {
    let rect = plane.visible_rect();
    let stride = plane.stride_samples();
    let width = rect.width();
    let height = rect.height();
    if width == 0
        || height == 0
        || stride < width
        || rect
            .x()
            .checked_add(width)
            .is_none_or(|row_end| row_end > stride)
    {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    let start = rect
        .y()
        .checked_mul(stride)
        .and_then(|v| v.checked_add(rect.x()))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let span = height
        .checked_sub(1)
        .and_then(|hm1| hm1.checked_mul(stride))
        .and_then(|v| v.checked_add(width))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let end = start
        .checked_add(span)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let slice = plane
        .samples()
        .get(start..end)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    Ok(ImageStore {
        buffer: Cow::Borrowed(slice),
        channels: 1,
        width,
        height,
        stride,
        bit_depth: usize::from(T::DEPTH.bits()),
    })
}

pub(super) fn strided_dest_store<T: ResampleSample>(
    samples: &mut [T],
    x0: usize,
    y0: usize,
    width: usize,
    height: usize,
    stride: usize,
) -> Result<ImageStoreMut<'_, T, 1>> {
    if width == 0
        || height == 0
        || stride < width
        || x0.checked_add(width).is_none_or(|row_end| row_end > stride)
    {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    let start = y0
        .checked_mul(stride)
        .and_then(|v| v.checked_add(x0))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let span = height
        .checked_sub(1)
        .and_then(|hm1| hm1.checked_mul(stride))
        .and_then(|v| v.checked_add(width))
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let end = start
        .checked_add(span)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let slice = samples
        .get_mut(start..end)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    Ok(ImageStoreMut {
        buffer: BufferStore::Borrowed(slice),
        channels: 1,
        width,
        height,
        stride,
        bit_depth: usize::from(T::DEPTH.bits()),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "borrowed plane resampling takes the cached plan, geometry, stride, and reusable scratch"
)]
pub(super) fn resample_plane<T: ResampleSample>(
    cache: &PlanCache,
    filter: AtlasResamplingFilter,
    source: PlaneRef<'_, T>,
    dest: &mut [T],
    x0: usize,
    y0: usize,
    full_width: u32,
    full_height: u32,
    dest_stride: usize,
    scratch: &mut ScratchBuffers,
) -> Result<()> {
    let rect = source.visible_rect();
    let key = PlanKey {
        filter,
        depth: T::DEPTH,
        src_w: u32::try_from(rect.width()).map_err(|_| AtlasCompositionError::InvalidLayout)?,
        src_h: u32::try_from(rect.height()).map_err(|_| AtlasCompositionError::InvalidLayout)?,
        dst_w: full_width,
        dst_h: full_height,
    };
    let cached = cache
        .get(&key)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let src_store = visible_source_store(source)?;
    let mut dst_store = strided_dest_store(
        dest,
        x0,
        y0,
        full_width as usize,
        full_height as usize,
        dest_stride,
    )?;
    T::execute_plan(cached, &src_store, &mut dst_store, scratch)
}
