// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain synthesis.

use fearless_simd::{Simd, i16x8, i16x16, i16x32, i32x8, prelude::*, u8x16, u8x32, u16x16};

use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};

use crate::error::{len_err, ovf};
use crate::{
    DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, Plane, PlaneId, PlaneRect,
    PlaneSize, ReconError, ReconSample, Result,
};

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
mod scale;
mod template;
use scale::{add_luma_noise_row, add_wide_scale_noise_row, scale_index_row};
use template::{GrainTemplates, generate_grain};

const LUMA_GRAIN_WIDTH: usize = 82;
const LUMA_GRAIN_HEIGHT: usize = 73;
const LUMA_GRAIN_BASE: usize = 3;

struct ActiveFilmGrain<'a> {
    model: &'a FilmGrainModel,
    grain_seed: u16,
}

/// Applies AV2 § 7.21.7 display film grain to a decoded frame using the runtime-selected SIMD backend.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_film_grain<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
) -> Result<DecodedFrame<T>> {
    let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
        .map_err(|_| ovf("film grain SIMD backend"))?;
    apply_film_grain_into_with(
        resolved.backend(),
        crate::KernelSelection::of(resolved),
        frame,
        model,
        grain_seed,
        FramePlaneSamples::default(),
    )
}

/// `apply_film_grain` using the caller's startup-selected static SIMD backend `backend`.
#[inline(never)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_film_grain_into_with<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: crate::KernelSelection,
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
    spare: FramePlaneSamples<T>,
) -> Result<DecodedFrame<T>> {
    splot_core::with_simd!(backend, simd =>
        apply_film_grain_simd(simd, kernels, frame, model, grain_seed, spare)
    )
}

#[derive(Clone, Copy)]
struct SourcePlane<'a, T> {
    samples: &'a [T],
    stride: usize,
    width: usize,
}

impl<'a, T: ReconSample> SourcePlane<'a, T> {
    fn from_plane(plane: &'a Plane<T>, width: usize, height: usize) -> Result<Self> {
        let rect = plane.visible_rect();
        if rect.height() != height || rect.width() != width {
            return Err(len_err(width, rect.width()));
        }
        let stride = plane.stride_samples();
        let samples = if height == 0 {
            &[]
        } else {
            &plane.samples()[rect.y() * stride + rect.x()..]
        };
        Ok(Self {
            samples,
            stride,
            width,
        })
    }

    #[inline]
    fn row(&self, row: usize) -> &'a [T] {
        let start = row * self.stride;
        &self.samples[start..start + self.width]
    }
}

fn apply_film_grain_simd<S: Simd, T: ReconSample>(
    simd: S,
    kernels: crate::KernelSelection,
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
    mut spare: FramePlaneSamples<T>,
) -> Result<DecodedFrame<T>> {
    let (visible, pixel_format) = (frame.visible_luma_rect(), frame.pixel_format());
    let (width, height) = (visible.width(), visible.height());
    let (sub_x, sub_y) = (
        usize::from(pixel_format.subsampling_x()),
        usize::from(pixel_format.subsampling_y()),
    );
    let geometry = GrainGeometry {
        widths: plane_axis_lengths(width, sub_x),
        heights: plane_axis_lengths(height, sub_y),
        sub_x,
        sub_y,
        bit_depth: frame.bit_depth().bits(),
    };
    let mut sources = [SourcePlane {
        samples: &[],
        stride: 0,
        width: 0,
    }; 3];
    let mut num_planes = 0usize;
    for (i, plane) in [Some(frame.y()), frame.u(), frame.v()]
        .into_iter()
        .take(pixel_format.num_planes())
        .map_while(|p| p)
        .enumerate()
    {
        sources[i] = SourcePlane::from_plane(plane, geometry.widths[i], geometry.heights[i])?;
        num_planes += 1;
    }
    let [y, u, v] = synthesize(
        simd,
        kernels,
        &sources[..num_planes],
        &geometry,
        &ActiveFilmGrain { model, grain_seed },
        &mut spare,
    )?;
    let info = DecodedFrameInfo::new(
        frame.output_index(),
        frame.bit_depth(),
        pixel_format,
        PlaneSize::new(width, height)?,
        PlaneRect::new(0, 0, width, height)?,
    )?;
    let to_plane = |w, h, dst: GrainDestination<T>| -> Result<Plane<T>> {
        Plane::from_buf(
            PlaneSize::new(w, h)?,
            dst.stride,
            PlaneRect::new(0, 0, w, h)?,
            dst.samples,
        )
    };
    let cs = pixel_format.chroma_size(visible.size())?;
    let chroma = |dst| cs.map(|s| to_plane(s.width(), s.height(), dst)).transpose();
    DecodedFrame::try_new(
        info,
        FramePlanes::new(to_plane(width, height, y)?, chroma(u)?, chroma(v)?),
    )
}

struct GrainGeometry {
    widths: [usize; 3],
    heights: [usize; 3],
    sub_x: usize,
    sub_y: usize,
    bit_depth: u8,
}

#[derive(Default)]
struct GrainDestination<T: ReconSample> {
    samples: crate::PlaneBuf<T>,
    stride: usize,
}

impl<T: ReconSample> GrainDestination<T> {
    fn with_rows(
        width: usize,
        height: usize,
        mut samples: crate::PlaneBuf<T>,
        pool: Option<&crate::PlanePool>,
    ) -> Self {
        let stride = crate::plane_buf::plane_stride::<T>(width).unwrap_or(width);
        let len = stride * height;
        if let Some(pool) = pool
            && samples.capacity() < len
        {
            pool.recycle(core::mem::take(&mut samples));
            samples = pool.take(len);
        }
        samples.resize(len, T::default());
        Self { samples, stride }
    }

    #[inline]
    fn row_mut(&mut self, row: usize, width: usize) -> &mut [T] {
        let start = row * self.stride;
        if width < self.stride {
            self.samples[start + width..start + self.stride].fill(T::default());
        }
        &mut self.samples[start..start + width]
    }
}

struct PlaneNoise {
    lut: ScaleLut,
    max: i32,
    mix: Option<ChromaMix>,
}

#[derive(Clone, Copy)]
pub(crate) struct ChromaMix {
    luma_mult: i16,
    mult: i16,
    offset: i32,
}

#[derive(Default)]
struct RowScratch {
    noise: Vec<i16>,
    index: Vec<i16>,
    scale: Vec<i16>,
}

#[derive(Default)]
pub(crate) struct FilmGrainScratch {
    templates: GrainTemplates,
    stripes: [Stripe; 2],
    rows: RowScratch,
}

fn synthesize<S: Simd, T: ReconSample>(
    simd: S,
    kernels: crate::KernelSelection,
    sources: &[SourcePlane<'_, T>],
    geometry: &GrainGeometry,
    grain: &ActiveFilmGrain<'_>,
    spare: &mut FramePlaneSamples<T>,
) -> Result<[GrainDestination<T>; 3]> {
    let (model, bit_depth, num_planes, pool) = (
        grain.model,
        geometry.bit_depth,
        sources.len(),
        spare.pool.clone(),
    );
    let mut outputs = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| {
        let i = plane.index();
        if i >= num_planes {
            return GrainDestination::default();
        }
        GrainDestination::with_rows(
            geometry.widths[i],
            geometry.heights[i],
            spare.take(plane),
            pool.as_deref(),
        )
    });
    let (min_value, max_luma, max_chroma) = output_ranges(grain, bit_depth);
    let noise: [Option<PlaneNoise>; 3] = core::array::from_fn(|p| {
        (p < num_planes)
            .then(|| plane_noise(model, p, bit_depth, max_luma, max_chroma))
            .flatten()
    });
    for (p, output) in outputs[..num_planes].iter_mut().enumerate() {
        if noise[p].is_none() {
            let w = geometry.widths[p];
            for row in 0..geometry.heights[p] {
                output.row_mut(row, w).copy_from_slice(sources[p].row(row)); // splot-copy-ok: pass through an ungrained plane
            }
        }
    }
    if noise[..num_planes].iter().all(Option::is_none) {
        return Ok(outputs);
    }

    let mut gs = pool
        .as_deref()
        .map(crate::PlanePool::take_grain)
        .unwrap_or_default();
    let result = (|| -> Result<()> {
        let grain_range = (-(1_i32 << (bit_depth - 1)), (1_i32 << (bit_depth - 1)) - 1);
        generate_grain(
            simd,
            grain,
            geometry.sub_x,
            geometry.sub_y,
            bit_depth,
            grain_range,
            &mut gs.templates,
        )?;
        let luma_size = if model.film_grain_block_size { 32 } else { 16 };
        let chroma_width = if num_planes > 1 {
            geometry.widths[1]
        } else {
            0
        };
        for stripe in &mut gs.stripes {
            stripe.prepare(
                &geometry.widths[..num_planes],
                luma_size,
                geometry.sub_x,
                geometry.sub_y,
            );
        }
        gs.rows.noise.resize(geometry.widths[0], 0);
        gs.rows.index.resize(chroma_width, 0);
        gs.rows.scale.resize(chroma_width, 0);
        let active: [bool; 3] = noise.each_ref().map(Option::is_some);
        let (templates, stripes, scratch) = (&gs.templates, &mut gs.stripes, &mut gs.rows);
        for luma_num in 0..stripe_count(geometry.heights[0], luma_size) {
            let current = luma_num & 1;
            fill_stripe(
                simd,
                &mut stripes[current],
                luma_num,
                geometry,
                active,
                luma_size,
                grain,
                templates,
                grain_range,
            );
            for (plane, plane_noise) in noise[..num_planes].iter().enumerate() {
                let Some(plane_noise) = plane_noise else {
                    continue;
                };
                let plane_sub_y = if plane > 0 { geometry.sub_y } else { 0 };
                let stripe_shift = 4 + usize::from(model.film_grain_block_size) - plane_sub_y;
                let blend_rows = if plane_sub_y == 0 { 2 } else { 1 };
                let (plane_width, stripe_width) =
                    (geometry.widths[plane], stripes[current].widths[plane]);
                let params = NoiseParams {
                    shift: model.grain_scaling_minus_8 + 8,
                    min: min_value,
                    max: plane_noise.max,
                    extra_bits: bit_depth - 8,
                };
                #[cfg(target_arch = "x86_64")]
                if let Some(v4) = kernels.avx512_v4()
                    && plane_width >= 128
                {
                    let row_start = luma_num << stripe_shift;
                    let rows =
                        (1 << stripe_shift).min(geometry.heights[plane].saturating_sub(row_start));
                    if rows > 0 && plane_width * rows >= 4096 {
                        validate_noise_max::<T>(params.max)?;
                        let cfg = avx512::StripeV4Params {
                            plane,
                            plane_width,
                            luma_width: geometry.widths[0],
                            row_start,
                            rows,
                            sub_x: geometry.sub_x,
                            sub_y: geometry.sub_y,
                            luma_size,
                            overlap: model.overlap_flag && luma_num > 0,
                            grain_range,
                            noise_params: params,
                            mix: plane_noise.mix,
                        };
                        let fresh_stripe = stripes[current].plane(plane);
                        let old_stripe = stripes[current ^ 1].plane(plane);
                        if let (Some(src_s), Some(luma_s), Some(dst_s)) = (
                            T::u8_slice(sources[plane].samples),
                            T::u8_slice(sources[0].samples),
                            T::u8_slice_mut(&mut outputs[plane].samples),
                        ) {
                            crate::avx512_v4::film_grain_stripe_u8(
                                v4,
                                src_s,
                                sources[plane].stride,
                                luma_s,
                                sources[0].stride,
                                dst_s,
                                outputs[plane].stride,
                                fresh_stripe,
                                old_stripe,
                                stripe_width,
                                &mut scratch.noise,
                                &mut scratch.index,
                                &plane_noise.lut,
                                cfg,
                            );
                            continue;
                        } else if let (Some(src_s), Some(luma_s), Some(dst_s)) = (
                            T::u16_slice(sources[plane].samples),
                            T::u16_slice(sources[0].samples),
                            T::u16_slice_mut(&mut outputs[plane].samples),
                        ) {
                            crate::avx512_v4::film_grain_stripe_u16(
                                v4,
                                src_s,
                                sources[plane].stride,
                                luma_s,
                                sources[0].stride,
                                dst_s,
                                outputs[plane].stride,
                                fresh_stripe,
                                old_stripe,
                                stripe_width,
                                &mut scratch.noise,
                                &mut scratch.index,
                                &plane_noise.lut,
                                cfg,
                            );
                            continue;
                        }
                    }
                }
                let row_kernels = if plane_width >= 128 {
                    kernels
                } else {
                    crate::KernelSelection::default()
                };
                for stripe_row in 0..(1 << stripe_shift) {
                    let row = (luma_num << stripe_shift) + stripe_row;
                    if row >= geometry.heights[plane] {
                        break;
                    }
                    let fresh = stripe_row_slice(
                        stripes[current].plane(plane),
                        stripe_width,
                        stripe_row,
                        plane_width,
                    );
                    let noise_row: &[i16] =
                        if model.overlap_flag && luma_num > 0 && stripe_row < blend_rows {
                            let old = stripe_row_slice(
                                stripes[current ^ 1].plane(plane),
                                stripe_width,
                                stripe_row + (luma_size >> plane_sub_y),
                                plane_width,
                            );
                            let weights = match (plane_sub_y, stripe_row) {
                                (0, 0) => [27, 17],
                                (0, _) => [17, 27],
                                _ => [23, 22],
                            };
                            let blended = &mut scratch.noise[..plane_width];
                            blend_noise_row(
                                simd,
                                row_kernels,
                                blended,
                                old,
                                fresh,
                                weights,
                                grain_range,
                            );
                            blended
                        } else {
                            fresh
                        };
                    let (src, output, lut) = (
                        sources[plane].row(row),
                        outputs[plane].row_mut(row, plane_width),
                        &plane_noise.lut,
                    );
                    if plane == 0 {
                        add_luma_noise_row(simd, row_kernels, output, src, lut, noise_row, params)?;
                        continue;
                    }
                    let luma = sources[0].row(row << geometry.sub_y);
                    let index = &mut scratch.index[..plane_width];
                    chroma_index_row(
                        simd,
                        row_kernels,
                        index,
                        src,
                        luma,
                        geometry.sub_x,
                        plane_noise.mix,
                        bit_depth,
                    )?;
                    match &lut.table {
                        ScaleTable::Flat(_) | ScaleTable::Bytes { .. } => {
                            let scale = &mut scratch.scale[..plane_width];
                            scale_index_row(simd, row_kernels, scale, index, lut);
                            add_noise_row(
                                simd,
                                row_kernels,
                                output,
                                src,
                                scale,
                                noise_row,
                                params,
                            )?;
                        }
                        ScaleTable::Wide {
                            planes,
                            coarse,
                            tail,
                        } => add_wide_scale_noise_row(
                            simd,
                            row_kernels,
                            output,
                            src,
                            Some(index),
                            noise_row,
                            planes,
                            coarse,
                            *tail,
                            lut.bit_depth,
                            params,
                        )?,
                    }
                }
            }
        }
        Ok(())
    })();
    if let Some(pool) = pool.as_deref() {
        pool.recycle_grain(gs);
    }
    result?;
    Ok(outputs)
}

fn plane_noise(
    model: &FilmGrainModel,
    plane: usize,
    bit_depth: u8,
    max_luma: i32,
    max_chroma: i32,
) -> Option<PlaneNoise> {
    let active = match plane {
        0 => model.num_y_points > 0,
        1 => model.num_cb_points > 0 || model.chroma_scaling_from_luma,
        _ => model.num_cr_points > 0 || model.chroma_scaling_from_luma,
    };
    if !active {
        return None;
    }
    let points = scaling_points_for_plane(model, plane);
    let mix = (plane > 0 && !model.chroma_scaling_from_luma).then(|| {
        let (luma_mult, mult, offset) = if plane == 1 {
            (model.cb_luma_mult, model.cb_mult, model.cb_offset)
        } else {
            (model.cr_luma_mult, model.cr_mult, model.cr_offset)
        };
        ChromaMix {
            luma_mult: i16::from(luma_mult.unwrap_or(128)) - 128,
            mult: i16::from(mult.unwrap_or(128)) - 128,
            offset: (i32::from(offset.unwrap_or(256)) - 256) << (bit_depth - 8),
        }
    });
    Some(PlaneNoise {
        lut: ScaleLut::from_points(points, bit_depth),
        max: if plane == 0 { max_luma } else { max_chroma },
        mix,
    })
}

#[derive(Clone, Copy)]
pub(super) struct PackedScaleLut {
    pub(super) bytes: [u8; 256],
    pub(super) min_s: i16,
    pub(super) min_d: i16,
    pub(super) s_bits: u8,
}

#[expect(clippy::large_enum_variant)]
pub(super) enum ScaleTable {
    Flat(u8),
    Bytes {
        table: [u8; 256],
        packed: Option<PackedScaleLut>,
    },
    Wide {
        planes: Box<[[u8; 256]; 4]>,
        coarse: Box<[i32; SCALING_LUT_LEN]>,
        tail: i32,
    },
}

pub(crate) struct ScaleLut {
    table: ScaleTable,
    bit_depth: u8,
}

impl ScaleLut {
    fn from_points(points: &[FilmGrainScalingPoint], bit_depth: u8) -> Self {
        let mut coarse = [0; SCALING_LUT_LEN];
        init_scaling_lut(points, &mut coarse);
        Self::new(&coarse, bit_depth)
    }

    fn new(coarse: &[i32; SCALING_LUT_LEN], bit_depth: u8) -> Self {
        let mut bytes = [0u8; 256];
        let fits = bit_depth <= 10
            && coarse[256] == coarse[255]
            && coarse[..256].iter().zip(&mut bytes).all(|(&value, slot)| {
                u8::try_from(value).is_ok_and(|byte| {
                    *slot = byte;
                    true
                })
            });
        let table = if !fits {
            let planes = Box::new(core::array::from_fn(|byte| {
                core::array::from_fn(|i| coarse[i].to_ne_bytes()[byte])
            }));
            ScaleTable::Wide {
                planes,
                coarse: Box::new(*coarse),
                tail: coarse[256],
            }
        } else if bytes.iter().all(|&b| b == bytes[0]) {
            ScaleTable::Flat(bytes[0])
        } else {
            let packed = (bit_depth > 8)
                .then(|| {
                    let (mut min_s, mut max_s, mut min_d, mut max_d) =
                        (coarse[0], coarse[0], i32::MAX, i32::MIN);
                    for pair in coarse.windows(2) {
                        let (s, d) = (pair[0], pair[1] - pair[0]);
                        (min_s, max_s, min_d, max_d) =
                            (min_s.min(s), max_s.max(s), min_d.min(d), max_d.max(d));
                    }
                    let bits = |span: u32| (u32::BITS - span.leading_zeros()) as u8;
                    let (s_bits, d_bits) =
                        (bits((max_s - min_s) as u32), bits((max_d - min_d) as u32));
                    (s_bits < 8 && s_bits + d_bits <= 8).then(|| PackedScaleLut {
                        bytes: core::array::from_fn(|x| {
                            ((coarse[x] - min_s) as u8)
                                | (((coarse[x + 1] - coarse[x] - min_d) as u8) << s_bits)
                        }),
                        min_s: min_s as i16,
                        min_d: min_d as i16,
                        s_bits,
                    })
                })
                .flatten();
            ScaleTable::Bytes {
                table: bytes,
                packed,
            }
        };
        Self { table, bit_depth }
    }
}

#[expect(clippy::too_many_arguments)]
fn chroma_index_row<S: Simd, T: ReconSample>(
    simd: S,
    kernels: crate::KernelSelection,
    index: &mut [i16],
    chroma: &[T],
    luma: &[T],
    sub_x: usize,
    mix: Option<ChromaMix>,
    bit_depth: u8,
) -> Result<()> {
    let columns = index.len().min(chroma.len());
    let needed = columns.checked_sub(1).map_or(0, |last| (last << sub_x) + 1);
    if luma.len() < needed {
        return Err(len_err(needed, luma.len()));
    }
    let max_index = (1_i32 << bit_depth) - 1;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && columns >= 32
    {
        if let (Some(chroma), Some(luma)) = (T::u8_slice(chroma), T::u8_slice(luma)) {
            crate::avx512_v4::film_grain_chroma_index_u8(
                v4, index, chroma, luma, sub_x, mix, max_index,
            );
            return Ok(());
        } else if let (Some(chroma), Some(luma)) = (T::u16_slice(chroma), T::u16_slice(luma)) {
            crate::avx512_v4::film_grain_chroma_index_u16(
                v4, index, chroma, luma, sub_x, mix, max_index,
            );
            return Ok(());
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    if let (Some(chroma), Some(luma)) = (T::u8_slice(chroma), T::u8_slice(luma)) {
        chroma_index_lanes(simd, index, chroma, luma, sub_x, mix, max_index);
    } else if let (Some(chroma), Some(luma)) = (T::u16_slice(chroma), T::u16_slice(luma)) {
        chroma_index_lanes(simd, index, chroma, luma, sub_x, mix, max_index);
    }
    Ok(())
}

#[inline]
fn last_group<T: Copy + Default, const N: usize>(values: &[T]) -> [T; N] {
    values
        .last_chunk::<N>()
        .copied()
        .unwrap_or_else(|| crate::sample_range::zero_padded_group(values))
}

#[inline]
fn store_last_group<T: Copy + Default, const N: usize>(
    values: &mut [T],
    store: impl FnOnce(&mut [T; N]),
) {
    if let Some(last) = values.last_chunk_mut::<N>() {
        store(last);
    } else {
        let mut group = [T::default(); N];
        store(&mut group);
        values.copy_from_slice(&group[..values.len()]); // splot-copy-ok: a row shorter than one group
    }
}

trait GrainLanes: Copy + Default {
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> i16x16<S>;
    fn load32<S: Simd>(simd: S, samples: &[Self; 32]) -> (i16x16<S>, i16x16<S>);
    fn store32<S: Simd>(low: i16x16<S>, high: i16x16<S>, samples: &mut [Self; 32]);
}

impl GrainLanes for u8 {
    #[inline]
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> i16x16<S> {
        let (low, high) = u8x16::load_array_ref(simd, samples).widen();
        simd.combine_u16x8(low, high).bitcast()
    }

    #[inline]
    fn load32<S: Simd>(simd: S, samples: &[Self; 32]) -> (i16x16<S>, i16x16<S>) {
        let (low, high) = u8x32::load_array_ref(simd, samples).widen();
        (low.bitcast(), high.bitcast())
    }

    #[inline]
    fn store32<S: Simd>(low: i16x16<S>, high: i16x16<S>, samples: &mut [Self; 32]) {
        low.bitcast::<u16x16<S>>()
            .narrow(high.bitcast::<u16x16<S>>())
            .store_array(samples);
    }
}

impl GrainLanes for u16 {
    #[inline]
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> i16x16<S> {
        u16x16::load_array_ref(simd, samples).bitcast()
    }

    #[inline]
    fn load32<S: Simd>(simd: S, samples: &[Self; 32]) -> (i16x16<S>, i16x16<S>) {
        let (halves, _) = samples.as_chunks::<16>();
        (
            Self::load16(simd, &halves[0]),
            Self::load16(simd, &halves[1]),
        )
    }

    #[inline]
    fn store32<S: Simd>(low: i16x16<S>, high: i16x16<S>, samples: &mut [Self; 32]) {
        let (halves, _) = samples.as_chunks_mut::<16>();
        low.bitcast::<u16x16<S>>().store_array(&mut halves[0]);
        high.bitcast::<u16x16<S>>().store_array(&mut halves[1]);
    }
}

#[inline]
fn chroma_index_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    index: &mut [i16],
    chroma: &[L],
    luma: &[L],
    sub_x: usize,
    mix: Option<ChromaMix>,
    max_index: i32,
) {
    splot_core::in_scope!(simd, {
        let weights = mix.map(|mix| {
            let lanes = i16x16::from_fn(simd, |lane| {
                if lane % 2 == 0 {
                    mix.luma_mult
                } else {
                    mix.mult
                }
            });
            (lanes, mix.offset)
        });
        let (zero, max) = (i32x8::splat(simd, 0), i32x8::splat(simd, max_index));
        let pair_average = |pairs: &[L; 32]| {
            splot_core::in_scope!(simd, {
                let (low, high) = L::load32(simd, pairs);
                let (even, odd) = low.deinterleave(high);
                (even + odd + 1) >> 1
            })
        };
        let merge = |average: i16x16<S>, orig: &[L; 16]| {
            weights.map_or(average, |(weights, offset)| {
                splot_core::in_scope!(simd, {
                    let (low, high) = average.interleave(L::load16(simd, orig));
                    let merge = |pairs: i16x16<S>| {
                        ((pairs.pairwise_dot_product(weights) >> 6) + offset).clamp(zero, max)
                    };
                    merge(low).narrow(merge(high))
                })
            })
        };
        let len = index.len().min(chroma.len());
        let (index, chroma) = (&mut index[..len], &chroma[..len]);
        let groups = index.as_chunks_mut::<16>().0.iter_mut();
        let groups = groups.zip(chroma.as_chunks::<16>().0);
        let mut done = 0;
        if sub_x == 1 {
            for ((slot, orig), pairs) in groups.zip(luma.as_chunks::<32>().0) {
                merge(pair_average(pairs), orig).store_array(slot);
                done += 16;
            }
        } else {
            for ((slot, orig), luma) in groups.zip(luma.as_chunks::<16>().0) {
                merge(L::load16(simd, luma), orig).store_array(slot);
                done += 16;
            }
        }
        if done == len {
            return;
        }
        let start = len.saturating_sub(16);
        let luma_end = luma.len().min(len << sub_x);
        let window = &luma[start << sub_x..luma_end];
        let average = if sub_x == 1 {
            let mut pairs: [L; 32] = last_group(window);
            if window.len() % 2 == 1
                && let Some(&last) = window.last()
            {
                pairs[window.len()] = last;
            }
            pair_average(&pairs)
        } else {
            L::load16(simd, &last_group(window))
        };
        let merged = merge(average, &last_group(chroma));
        store_last_group(index, |slot| merged.store_array(slot));
    });
}

#[derive(Clone, Copy)]
pub(crate) struct NoiseParams {
    shift: u8,
    min: i32,
    max: i32,
    extra_bits: u8,
}

fn validate_noise_max<T: ReconSample>(max: i32) -> Result<()> {
    let value = u16::try_from(max).map_err(|_| ovf("film grain sample maximum"))?;
    if value > T::MAX_VALUE {
        return Err(ReconError::SampleValueUnsupportedStorage {
            sample_type: T::TYPE_NAME,
            value,
            max: T::MAX_VALUE,
        });
    }
    Ok(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    kernels: crate::KernelSelection,
    dst: &mut [T],
    src: &[T],
    scale: &[i16],
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    validate_noise_max::<T>(params.max)?;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && dst.len().min(src.len()).min(scale.len()).min(noise.len()) >= 32
    {
        if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
            crate::avx512_v4::film_grain_add_noise_u8(v4, dst, src, scale, noise, params);
            return Ok(());
        } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
            crate::avx512_v4::film_grain_add_noise_u16(v4, dst, src, scale, noise, params);
            return Ok(());
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
        add_noise_lanes(simd, dst, src, scale, noise, params);
    } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
        add_noise_lanes(simd, dst, src, scale, noise, params);
    }
    Ok(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_noise_vector<S, V>(simd: S, orig: V, scale: V, noise: V, params: NoiseParams) -> V
where
    S: Simd,
    V: SimdInt<S, Element = i16>,
{
    let extra = u32::from(params.extra_bits);
    let product = if extra == 0 {
        scale * noise
    } else {
        let low = noise & V::splat(simd, (1 << extra) - 1);
        scale * (noise >> extra) + ((scale * low) >> extra)
    };
    let delta = ((product >> (u32::from(params.shift) - extra - 1)) + V::splat(simd, 1)) >> 1;
    (orig + delta).clamp(
        V::splat(simd, params.min as i16),
        V::splat(simd, params.max as i16),
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_noise_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    dst: &mut [L],
    src: &[L],
    scale: &[i16],
    noise: &[i16],
    params: NoiseParams,
) {
    splot_core::in_scope!(simd, {
        let group = |samples: &[L; 32], scale: &[i16; 32], noise: &[i16; 32]| {
            splot_core::in_scope!(simd, {
                let (orig_low, orig_high) = L::load32(simd, samples);
                let split =
                    |values: &[i16; 32]| simd.split_i16x32(i16x32::load_array_ref(simd, values));
                let (scale_low, scale_high) = split(scale);
                let (noise_low, noise_high) = split(noise);
                (
                    add_noise_vector(simd, orig_low, scale_low, noise_low, params),
                    add_noise_vector(simd, orig_high, scale_high, noise_high, params),
                )
            })
        };
        let len = dst.len().min(src.len()).min(scale.len()).min(noise.len());
        let (dst, src, scale, noise) = (&mut dst[..len], &src[..len], &scale[..len], &noise[..len]);
        for (((out, samples), scale), noise) in dst
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<32>().0)
            .zip(scale.as_chunks::<32>().0)
            .zip(noise.as_chunks::<32>().0)
        {
            let (low, high) = group(samples, scale, noise);
            L::store32(low, high, out);
        }
        if !len.is_multiple_of(32) {
            let (low, high) = group(&last_group(src), &last_group(scale), &last_group(noise));
            store_last_group(dst, |slot| L::store32(low, high, slot));
        }
    });
}

fn blend_noise_row<S: Simd>(
    simd: S,
    kernels: crate::KernelSelection,
    output: &mut [i16],
    old: &[i16],
    new: &[i16],
    weights: [i16; 2],
    (grain_min, grain_max): (i32, i32),
) {
    let len = output.len().min(old.len()).min(new.len());
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && len >= 32
    {
        crate::avx512_v4::film_grain_blend_row(
            v4,
            output,
            old,
            new,
            weights,
            (grain_min, grain_max),
        );
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    splot_core::in_scope!(simd, {
        let low = i16x16::splat(simd, grain_min as i16);
        let high = i16x16::splat(simd, grain_max as i16);
        let blend = |old: &[i16; 16], new: &[i16; 16]| {
            let sum = i16x16::load_array_ref(simd, old) * weights[0]
                + i16x16::load_array_ref(simd, new) * weights[1];
            ((sum + 16) >> 5).clamp(low, high)
        };
        if len < 16 {
            fn publish<const N: usize>(out: &mut [i16], filtered: &[i16; 16]) {
                let end = out.len() - N;
                out[..N].copy_from_slice(&filtered[..N]); // splot-copy-ok: publish the front of a short grain window
                out[end..].copy_from_slice(&filtered[N..2 * N]); // splot-copy-ok: publish the end of a short grain window
            }
            let filtered = blend(
                &crate::sample_range::overlapped(&old[..len]),
                &crate::sample_range::overlapped(&new[..len]),
            );
            let filtered = filtered.as_array();
            match len {
                0 => (),
                1 => publish::<1>(&mut output[..len], filtered),
                2..=3 => publish::<2>(&mut output[..len], filtered),
                4..=7 => publish::<4>(&mut output[..len], filtered),
                _ => publish::<8>(&mut output[..len], filtered),
            }
            return;
        }
        for ((slot, a), b) in output[..len]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(old[..len].as_chunks::<16>().0)
            .zip(new[..len].as_chunks::<16>().0)
        {
            blend(a, b).store_array(slot);
        }
        if !len.is_multiple_of(16)
            && let (Some(a), Some(b), Some(out)) = (
                old[..len].last_chunk::<16>(),
                new[..len].last_chunk::<16>(),
                output[..len].last_chunk_mut::<16>(),
            )
        {
            blend(a, b).store_array(out);
        }
    });
}

pub(crate) const SCALING_LUT_LEN: usize = 257;

fn scaling_points_for_plane(model: &FilmGrainModel, plane: usize) -> &[FilmGrainScalingPoint] {
    if plane == 0 || model.chroma_scaling_from_luma {
        &model.point_y
    } else if plane == 1 {
        &model.point_cb
    } else {
        &model.point_cr
    }
}

fn init_scaling_lut(points: &[FilmGrainScalingPoint], lut: &mut [i32; SCALING_LUT_LEN]) {
    let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
        return;
    };
    lut[..first.value.min(255) as usize].fill(first.scaling as i32);
    for pair in points.windows(2) {
        let (start_x, end_x) = (
            pair[0].value.min(255) as usize,
            pair[1].value.min(255) as usize,
        );
        if end_x <= start_x {
            continue;
        }
        let delta_x = (end_x - start_x) as i32;
        let delta = (pair[1].scaling as i32 - pair[0].scaling as i32)
            * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..(end_x - start_x) {
            lut[start_x + x] = pair[0].scaling as i32 + (((x as i32) * delta + 32768) >> 16);
        }
    }
    lut[last.value.min(255) as usize..256].fill(last.scaling as i32);
    lut[256] = lut[255];
}

#[derive(Default)]
struct Stripe {
    samples: Vec<i16>,
    offsets: [usize; 4],
    widths: [usize; 3],
    plane_count: usize,
}

impl Stripe {
    #[cfg(test)]
    fn new(plane_widths: &[usize], luma_size: usize, sub_x: usize, sub_y: usize) -> Self {
        let mut stripe = Self::default();
        stripe.prepare(plane_widths, luma_size, sub_x, sub_y);
        stripe
    }

    fn prepare(&mut self, plane_widths: &[usize], luma_size: usize, sub_x: usize, sub_y: usize) {
        self.offsets = [0; 4];
        self.widths = [0; 3];
        let mut total = 0usize;
        for (plane, &width) in plane_widths.iter().enumerate() {
            let plane_sub_x = if plane > 0 { sub_x } else { 0 };
            let plane_sub_y = if plane > 0 { sub_y } else { 0 };
            let stripe_width = width + ((luma_size + 2) >> plane_sub_x) + 2;
            let stripe_height = (luma_size + 2) >> plane_sub_y;
            self.widths[plane] = stripe_width;
            self.offsets[plane] = total;
            total += stripe_width * stripe_height;
            self.offsets[plane + 1] = total;
        }
        self.samples.resize(total, 0);
        self.plane_count = plane_widths.len();
    }

    fn plane(&self, plane: usize) -> &[i16] {
        &self.samples[self.offsets[plane]..self.offsets[plane + 1]]
    }

    fn plane_mut(&mut self, plane: usize) -> &mut [i16] {
        &mut self.samples[self.offsets[plane]..self.offsets[plane + 1]]
    }
}

fn stripe_row_slice(stripe: &[i16], stripe_width: usize, row: usize, width: usize) -> &[i16] {
    &stripe[row * stripe_width..row * stripe_width + width]
}

#[expect(clippy::too_many_arguments)]
fn fill_stripe<S: Simd>(
    simd: S,
    stripe: &mut Stripe,
    luma_num: usize,
    geometry: &GrainGeometry,
    active: [bool; 3],
    luma_size: usize,
    grain: &ActiveFilmGrain<'_>,
    templates: &GrainTemplates,
    grain_range: (i32, i32),
) {
    let luma_rand = luma_num * (luma_size >> 4);
    let mut register = grain.grain_seed
        ^ ((((luma_rand * 37 + 178) & 255) as u16) << 8)
        ^ ((luma_rand * 173 + 105) & 255) as u16;
    let step = luma_size >> 1;
    let half_width = geometry.widths[0].div_ceil(2);
    let block_size = usize::from(grain.model.film_grain_block_size);
    let mut block_x = 0usize;
    while block_x < half_width {
        let mut offset = || {
            register = advance_four(register);
            (usize::from((register >> 4) & 511) * (3 - block_size)) >> 6
        };
        let offset_y = offset();
        let offset_x = offset();
        for plane in (0..stripe.plane_count).filter(|&plane| active[plane]) {
            fill_stripe_plane(
                simd,
                stripe,
                plane,
                block_x,
                (offset_x, offset_y),
                geometry,
                luma_size,
                grain,
                templates,
                grain_range,
            );
        }
        block_x += step;
    }
}

#[expect(clippy::too_many_arguments)]
fn fill_stripe_plane<S: Simd>(
    simd: S,
    stripe: &mut Stripe,
    plane: usize,
    block_x: usize,
    (offset_x, offset_y): (usize, usize),
    geometry: &GrainGeometry,
    luma_size: usize,
    grain: &ActiveFilmGrain<'_>,
    templates: &GrainTemplates,
    (grain_min, grain_max): (i32, i32),
) {
    let (plane_sub_x, plane_sub_y) = if plane > 0 {
        (geometry.sub_x, geometry.sub_y)
    } else {
        (0, 0)
    };
    let plane_offset = |off: usize, sub: usize| if sub == 1 { 6 + off } else { 9 + off * 2 };
    let (plane_offset_x, plane_offset_y) = (
        plane_offset(offset_x, plane_sub_x),
        plane_offset(offset_y, plane_sub_y),
    );
    let (block_height, block_width) = (
        (luma_size + 2) >> plane_sub_y,
        (luma_size + 2) >> plane_sub_x,
    );
    let (template, template_width) = match plane {
        0 => (&templates.y[..], LUMA_GRAIN_WIDTH),
        1 => (&templates.cb[..], templates.chroma_width),
        _ => (&templates.cr[..], templates.chroma_width),
    };
    let blend: &'static [[i16; 2]] = if !grain.model.overlap_flag || block_x == 0 {
        &[]
    } else if plane_sub_x == 0 {
        &[[27, 17], [17, 27]]
    } else {
        &[[23, 22]]
    };
    let block = GrainBlock {
        template,
        template_width,
        source: plane_offset_y * template_width + plane_offset_x,
        stripe_width: stripe.widths[plane],
        target: block_x << (1 - plane_sub_x),
        rows: block_height,
        blend,
        range: (grain_min as i16, grain_max as i16),
    };
    let target = stripe.plane_mut(plane);
    match block_width {
        34 => block.copy::<S, 34>(simd, target),
        18 => block.copy::<S, 18>(simd, target),
        17 => block.copy::<S, 17>(simd, target),
        _ => block.copy::<S, 9>(simd, target),
    }
}

struct GrainBlock<'a> {
    template: &'a [i16],
    template_width: usize,
    source: usize,
    stripe_width: usize,
    target: usize,
    rows: usize,
    blend: &'static [[i16; 2]],
    range: (i16, i16),
}

impl GrainBlock<'_> {
    #[inline]
    fn copy<S: Simd, const WIDTH: usize>(&self, simd: S, stripe: &mut [i16]) {
        splot_core::in_scope!(simd, {
            let blend = (!self.blend.is_empty()).then(|| {
                let mut weights = [0, 32, 0, 32, 0, 32, 0, 32];
                let (mut low, mut high) = ([i16::MIN; 8], [i16::MAX; 8]);
                for (col, pair) in self.blend.iter().enumerate().take(2) {
                    [weights[2 * col], weights[2 * col + 1]] = *pair;
                    (low[col], high[col]) = self.range;
                }
                (
                    i16x8::load_array(simd, weights),
                    i16x8::load_array(simd, low),
                    i16x8::load_array(simd, high),
                )
            });
            for row in 0..self.rows {
                let (Some(source), Some(target)) = (
                    self.template
                        .get(self.source + row * self.template_width..)
                        .and_then(<[i16]>::first_chunk::<WIDTH>),
                    stripe
                        .get_mut(self.target + row * self.stripe_width..)
                        .and_then(<[i16]>::first_chunk_mut::<WIDTH>),
                ) else {
                    return;
                };
                if let (Some((weights, low, high)), Some(old), Some(new)) =
                    (blend, target.first_chunk::<8>(), source.first_chunk::<8>())
                {
                    let (old, new) = (i16x8::load_array(simd, *old), i16x8::load_array(simd, *new));
                    let sums =
                        simd.pairwise_dot_product_i16x8(simd.zip_low_i16x8(old, new), weights);
                    let sums = (sums + 16) >> 5;
                    let [a, b, c, d, ..] =
                        simd.narrow_i32x4(sums, sums).max(low).min(high).to_array();
                    *target = *source;
                    if let Some(head) = target.first_chunk_mut::<4>() {
                        *head = [a, b, c, d];
                    }
                } else {
                    *target = *source;
                }
            }
        });
    }
}

fn output_ranges(grain: &ActiveFilmGrain<'_>, bit_depth: u8) -> (i32, i32, i32) {
    let shift = bit_depth - 8;
    if grain.model.clip_to_restricted_range {
        let max_luma = 235 << shift;
        (
            16 << shift,
            max_luma,
            if grain.model.mc_identity {
                max_luma
            } else {
                240 << shift
            },
        )
    } else {
        let max = (256 << shift) - 1;
        (0, max, max)
    }
}

fn stripe_count(height: usize, luma_size: usize) -> usize {
    height.div_ceil(2).div_ceil(luma_size >> 1)
}

fn plane_axis_lengths(length: usize, subsampling: usize) -> [usize; 3] {
    let chroma = (length + subsampling) >> subsampling;
    [length, chroma, chroma]
}

#[cfg(test)]
fn scale_lut(lut: &[i32; SCALING_LUT_LEN], index: i32, bit_depth: u8) -> i32 {
    let shift = bit_depth - 8;
    let x = (index >> shift).clamp(0, 255) as usize;
    let rem = index - ((x as i32) << shift);
    let start = lut[x];
    start + round2((lut[x + 1] - start) * rem, shift)
}

#[cfg(test)]
fn round2(value: i32, shift: u8) -> i32 {
    crate::math::round2_i32(value, u32::from(shift))
}

fn advance_four(r: u16) -> u16 {
    (r >> 4) | ((r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) << 12)
}

#[cfg(test)]
struct GrainRng {
    register: u16,
}

#[cfg(test)]
impl GrainRng {
    const fn new(seed: u16) -> Self {
        Self { register: seed }
    }

    fn get(&mut self, bits: usize) -> usize {
        let bit =
            ((self.register) ^ (self.register >> 1) ^ (self.register >> 3) ^ (self.register >> 12))
                & 1;
        self.register = (self.register >> 1) | (bit << 15);
        usize::from((self.register >> (16 - bits)) & ((1_u16 << bits) - 1))
    }
}

#[cfg(test)]
mod tests;
