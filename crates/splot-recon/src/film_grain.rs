// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain synthesis.
//!
//! The § 7.21.7.5 noise image is never materialized: each noise stripe is
//! built, blended with its predecessor's overlap rows and added to the output
//! rows it covers before the next stripe replaces the older buffer. Output
//! rows start as copies of the source rows and take their noise in place;
//! chroma reads the untouched source luma, as § 7.21.7.5 adds luma noise last.
//!
//! Every plane resolves its 256-entry `ScalingLut` once per frame so SIMD
//! table lookups run directly over sample vectors (interpolating adjacent
//! entries at 10 bits). At 8 and 10 bits the scaled noise fits `i16` lanes:
//! a table value is at most 255 and the grain lies in `GrainMin..=GrainMax`,
//! so `|scale * noise| <= 32640` at 8 bits.

use fearless_simd::{Simd, i16x8, i16x16, i16x32, i32x8, prelude::*, u8x16, u8x32, u16x16};

use splot_core::headers::film_grain::{FilmGrainModel, FilmGrainScalingPoint};

use crate::{
    DecodedFrame, DecodedFrameInfo, FramePlaneSamples, FramePlanes, Plane, PlaneId, PlaneRect,
    PlaneSize, ReconError, ReconSample, Result,
};

mod scale;
mod template;
use scale::{add_luma_noise_row, add_wide_scale_noise_row, scale_index_row};
#[cfg(target_arch = "x86_64")]
pub(crate) use scale::{add_luma_noise_u8, add_luma_noise_u16};
use template::{GrainTemplates, generate_grain};

const LUMA_GRAIN_WIDTH: usize = 82;
const LUMA_GRAIN_HEIGHT: usize = 73;
const LUMA_GRAIN_BASE: usize = 3;

struct ActiveFilmGrain<'a> {
    model: &'a FilmGrainModel,
    grain_seed: u16,
}

/// Applies AV2 § 7.21.7 display film grain to a decoded frame using the
/// runtime-selected SIMD backend.
///
/// # Errors
///
/// Returns [`ReconError`](crate::ReconError) if the synthesized frame geometry
/// or sample representation cannot be constructed.
pub fn apply_film_grain<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
) -> Result<DecodedFrame<T>> {
    let backend = crate::auto_backend().ok_or(ReconError::ArithmeticOverflow {
        context: "film grain SIMD backend",
    })?;
    apply_film_grain_into_with(
        backend,
        crate::KernelSelection::default(),
        frame,
        model,
        grain_seed,
        FramePlaneSamples::default(),
    )
}

/// [`apply_film_grain`] using the caller's startup-selected static
/// SIMD backend `backend`.
///
/// # Errors
///
/// See [`apply_film_grain`].
#[inline(never)]
pub fn apply_film_grain_into_with<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    kernels: crate::KernelSelection,
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
    spare: FramePlaneSamples<T>,
) -> Result<DecodedFrame<T>> {
    #[cfg(target_arch = "x86_64")]
    let wide = kernels.wide().filter(|_| frame.bit_depth().bits() <= 10);
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    splot_core::with_simd!(backend, simd => {
        let add_noise = |row: &mut [T], scale: &[i16], noise: &[i16], params| {
            #[cfg(target_arch = "x86_64")]
            if let Some(wide) = wide {
                if let Some(row) = T::u8_slice_mut(row) {
                    return (wide.grain_u8)(row, scale, noise, params);
                }
                if let Some(row) = T::u16_slice_mut(row) {
                    return (wide.grain_u16)(row, scale, noise, params);
                }
            }
            add_noise_row::<_, _, false>(simd, row, scale, noise, params)
        };
        let add_luma_noise = |row: &mut [T], lut: &ScaleLut, noise: &[i16], params| {
            #[cfg(target_arch = "x86_64")]
            if let Some(wide) = wide
                && let ScaleTable::Bytes { table, .. } = &lut.table
            {
                if let Some(row) = T::u8_slice_mut(row) {
                    return (wide.luma_grain_u8)(row, table, noise, params);
                }
                if let Some(row) = T::u16_slice_mut(row) {
                    return (wide.luma_grain_u16)(row, table, noise, params);
                }
            }
            add_luma_noise_row(simd, row, lut, noise, params)
        };
        apply_film_grain_simd(
            simd,
            frame,
            model,
            grain_seed,
            spare,
            add_noise,
            add_luma_noise,
        )
    })
}

fn apply_film_grain_simd<S: Simd, T: ReconSample>(
    simd: S,
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    grain_seed: u16,
    mut spare: FramePlaneSamples<T>,
    add_noise: impl Fn(&mut [T], &[i16], &[i16], NoiseParams) -> Result<()>,
    add_luma_noise: impl Fn(&mut [T], &ScaleLut, &[i16], NoiseParams) -> Result<()>,
) -> Result<DecodedFrame<T>> {
    let grain = ActiveFilmGrain { model, grain_seed };
    let visible = frame.visible_luma_rect();
    let width = visible.width();
    let height = visible.height();
    let pixel_format = frame.pixel_format();
    let sub_x = usize::from(pixel_format.subsampling_x());
    let sub_y = usize::from(pixel_format.subsampling_y());
    let geometry = GrainGeometry {
        widths: plane_axis_lengths(width, sub_x),
        heights: plane_axis_lengths(height, sub_y),
        sub_x,
        sub_y,
        bit_depth: frame.bit_depth().bits(),
    };
    let planes = [Some(frame.y()), frame.u(), frame.v()];
    let sources: Vec<Vec<&[T]>> = planes
        .into_iter()
        .take(pixel_format.num_planes())
        .map_while(|plane| plane)
        .enumerate()
        .map(|(index, plane)| {
            plane
                .visible_rows()
                .map(|row| row.get(..geometry.widths[index]).unwrap_or(&[]))
                .collect()
        })
        .collect();
    for (index, rows) in sources.iter().enumerate() {
        if rows.len() != geometry.heights[index]
            || rows.iter().any(|row| row.len() != geometry.widths[index])
        {
            return Err(ReconError::BufferLengthMismatch {
                expected: geometry.widths[index],
                actual: rows.first().map_or(0, |row| row.len()),
            });
        }
    }
    let mut outputs = synthesize(
        simd,
        &sources,
        &geometry,
        &grain,
        &mut spare,
        add_noise,
        add_luma_noise,
    )?
    .into_iter();

    let info = DecodedFrameInfo::new(
        frame.output_index(),
        frame.bit_depth(),
        pixel_format,
        PlaneSize::new(width, height)?,
        PlaneRect::new(0, 0, width, height)?,
    )?;
    let y = outputs.next().ok_or(ReconError::BufferLengthMismatch {
        expected: width,
        actual: 0,
    })?;
    let y = plane_from_visible(width, height, y)?;
    let chroma_size = pixel_format.chroma_size(visible.size())?;
    let mut chroma = || -> Result<Option<Plane<T>>> {
        match (chroma_size, outputs.next()) {
            (Some(size), Some(samples)) => Ok(Some(plane_from_visible(
                size.width(),
                size.height(),
                samples,
            )?)),
            _ => Ok(None),
        }
    };
    let u = chroma()?;
    let v = chroma()?;

    DecodedFrame::try_new(info, FramePlanes::new(y, u, v))
}

struct GrainGeometry {
    widths: [usize; 3],
    heights: [usize; 3],
    sub_x: usize,
    sub_y: usize,
    bit_depth: u8,
}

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
        samples.clear();
        samples.reserve_exact(len);
        Self { samples, stride }
    }

    /// Appends a copy of `source` as the next row and returns it for its noise.
    fn push_row(&mut self, source: &[T]) -> &mut [T] {
        let start = self.samples.len();
        self.samples.append_samples(source); // splot-copy-ok: a film-grain output row starts as its source row
        self.samples.resize(start + self.stride, T::default());
        &mut self.samples[start..start + source.len()]
    }
}

fn plane_from_visible<T: ReconSample>(
    width: usize,
    height: usize,
    destination: GrainDestination<T>,
) -> Result<Plane<T>> {
    let size = PlaneSize::new(width, height)?;
    let rect = PlaneRect::new(0, 0, width, height)?;
    Plane::from_buf(size, destination.stride, rect, destination.samples)
}

/// How one plane takes its noise; planes without one pass through unchanged.
struct PlaneNoise {
    lut: ScaleLut,
    max: i32,
    /// § 7.21.7.5 `merged` weights and offset of a chroma plane that does not
    /// scale from luma.
    mix: Option<ChromaMix>,
}

#[derive(Clone, Copy)]
struct ChromaMix {
    luma_mult: i16,
    mult: i16,
    offset: i32,
}

/// Per-row working storage shared by every plane.
struct RowScratch {
    noise: Vec<i16>,
    index: Vec<i16>,
    scale: Vec<i16>,
}

fn synthesize<S: Simd, T: ReconSample>(
    simd: S,
    sources: &[Vec<&[T]>],
    geometry: &GrainGeometry,
    grain: &ActiveFilmGrain<'_>,
    spare: &mut FramePlaneSamples<T>,
    add_noise: impl Fn(&mut [T], &[i16], &[i16], NoiseParams) -> Result<()>,
    add_luma_noise: impl Fn(&mut [T], &ScaleLut, &[i16], NoiseParams) -> Result<()>,
) -> Result<Vec<GrainDestination<T>>> {
    let model = grain.model;
    let bit_depth = geometry.bit_depth;
    let num_planes = sources.len();
    let pool = spare.pool.clone();
    let mut outputs: Vec<GrainDestination<T>> = [PlaneId::Y, PlaneId::U, PlaneId::V]
        .into_iter()
        .take(num_planes)
        .map(|plane| {
            let index = plane.index();
            let samples = spare.take(plane);
            GrainDestination::with_rows(
                geometry.widths[index],
                geometry.heights[index],
                samples,
                pool.as_deref(),
            )
        })
        .collect();
    let (min_value, max_luma, max_chroma) = output_ranges(grain, bit_depth);
    let noise: [Option<PlaneNoise>; 3] = core::array::from_fn(|plane| {
        (plane < num_planes)
            .then(|| plane_noise(model, plane, bit_depth, max_luma, max_chroma))
            .flatten()
    });
    for (plane, output) in outputs.iter_mut().enumerate() {
        if noise[plane].is_none() {
            for row in &sources[plane] {
                output.push_row(row);
            }
        }
    }
    if noise[..num_planes].iter().all(Option::is_none) {
        return Ok(outputs);
    }

    let grain_range = (-(1_i32 << (bit_depth - 1)), (1_i32 << (bit_depth - 1)) - 1);
    let templates = generate_grain(
        simd,
        grain,
        geometry.sub_x,
        geometry.sub_y,
        bit_depth,
        grain_range,
    )?;
    let luma_size = if model.film_grain_block_size { 32 } else { 16 };
    let width = geometry.widths[0];
    let chroma_width = if num_planes > 1 {
        geometry.widths[1]
    } else {
        0
    };
    let widths = &geometry.widths[..num_planes];
    let mut stripes = [
        Stripe::new(widths, luma_size, geometry.sub_x, geometry.sub_y),
        Stripe::new(widths, luma_size, geometry.sub_x, geometry.sub_y),
    ];
    let mut scratch = RowScratch {
        noise: vec![0; width],
        index: vec![0; chroma_width],
        scale: vec![0; chroma_width],
    };
    let active: [bool; 3] = noise.each_ref().map(Option::is_some);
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
            &templates,
            grain_range,
        );
        for (plane, plane_noise) in noise[..num_planes].iter().enumerate() {
            let Some(plane_noise) = plane_noise else {
                continue;
            };
            let plane_sub_y = if plane > 0 { geometry.sub_y } else { 0 };
            let stripe_shift = 4 + usize::from(model.film_grain_block_size) - plane_sub_y;
            let blend_rows = if plane_sub_y == 0 { 2 } else { 1 };
            let plane_width = geometry.widths[plane];
            let stripe_width = stripes[current].widths[plane];
            let params = NoiseParams {
                shift: model.grain_scaling_minus_8 + 8,
                min: min_value,
                max: plane_noise.max,
                extra_bits: bit_depth - 8,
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
                        blend_noise_row(simd, blended, old, fresh, weights, grain_range);
                        blended
                    } else {
                        fresh
                    };
                let output = outputs[plane].push_row(sources[plane][row]);
                let lut = &plane_noise.lut;
                if plane == 0 {
                    add_luma_noise(output, lut, noise_row, params)?;
                    continue;
                }
                let luma = sources[0][row << geometry.sub_y];
                let index = &mut scratch.index[..plane_width];
                chroma_index_row(
                    simd,
                    index,
                    output,
                    luma,
                    geometry.sub_x,
                    plane_noise.mix,
                    bit_depth,
                )?;
                match &lut.table {
                    ScaleTable::Flat(_) | ScaleTable::Bytes { .. } => {
                        let scale = &mut scratch.scale[..plane_width];
                        scale_index_row(simd, scale, index, lut);
                        add_noise(output, scale, noise_row, params)?;
                    }
                    ScaleTable::Wide { planes, tail } => {
                        add_wide_scale_noise_row(
                            simd,
                            output,
                            Some(index),
                            noise_row,
                            planes,
                            *tail,
                            lut.bit_depth,
                            params,
                        )?;
                    }
                }
            }
        }
    }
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

/// Single-byte packed `(scale - min_s, delta - min_d)` table for 9/10-bit
/// curves whose scale span and adjacent-entry delta span fit together in 8 bits.
#[derive(Clone, Copy)]
pub(super) struct PackedScaleLut {
    pub(super) bytes: [u8; 256],
    pub(super) min_s: i16,
    pub(super) min_d: i16,
    pub(super) s_bits: u8,
}

/// Exhaustive representation of a plane's `scale_lut` (§ 7.21.7.5).
#[expect(
    clippy::large_enum_variant,
    reason = "Bytes is the common 8/10-bit variant and stays inline to avoid per-plane heap allocation"
)]
pub(super) enum ScaleTable {
    /// Constant `0..=255` scale value across the entire plane.
    Flat(u8),
    /// Compact 256-byte table (`bit_depth <= 10`, `coarse[256] == coarse[255]`,
    /// entries in `0..=255`), plus an optional single-lookup packed table for
    /// 9/10-bit curves whose value and delta spans fit together in 8 bits.
    Bytes {
        table: [u8; 256],
        packed: Option<PackedScaleLut>,
    },
    /// Four 256-byte native-endian planes of `coarse[..256]` and `coarse[256]`
    /// cached once per frame for planes requiring 32-bit scaling.
    Wide {
        planes: Box<[[u8; 256]; 4]>,
        tail: i32,
    },
}

/// A plane's `scale_lut` (§ 7.21.7.5) ready for SIMD evaluation.
struct ScaleLut {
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
                match u8::try_from(value) {
                    Ok(byte) => {
                        *slot = byte;
                        true
                    }
                    Err(_) => false,
                }
            });
        let table = if !fits {
            let planes = Box::new(core::array::from_fn(|byte| {
                core::array::from_fn(|i| coarse[i].to_ne_bytes()[byte])
            }));
            ScaleTable::Wide {
                planes,
                tail: coarse[256],
            }
        } else if bytes.iter().all(|&b| b == bytes[0]) {
            ScaleTable::Flat(bytes[0])
        } else {
            let packed = (bit_depth > 8)
                .then(|| {
                    let (mut min_s, mut max_s) = (coarse[0], coarse[0]);
                    let (mut min_d, mut max_d) = (i32::MAX, i32::MIN);
                    for x in 0..256 {
                        let s = coarse[x];
                        let d = coarse[x + 1] - s;
                        min_s = min_s.min(s);
                        max_s = max_s.max(s);
                        min_d = min_d.min(d);
                        max_d = max_d.max(d);
                    }
                    let bits = |span: u32| (u32::BITS - span.leading_zeros()) as u8;
                    let s_bits = bits((max_s - min_s) as u32);
                    let d_bits = bits((max_d - min_d) as u32);
                    (s_bits < 8 && s_bits + d_bits <= 8).then(|| {
                        let packed_bytes = core::array::from_fn(|x| {
                            let s = (coarse[x] - min_s) as u8;
                            let d = (coarse[x + 1] - coarse[x] - min_d) as u8;
                            s | (d << s_bits)
                        });
                        PackedScaleLut {
                            bytes: packed_bytes,
                            min_s: min_s as i16,
                            min_d: min_d as i16,
                            s_bits,
                        }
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

/// § 7.21.7.5 `merged` scaling index of each chroma sample of a row.
///
/// # Errors
///
/// Returns [`ReconError::BufferLengthMismatch`] when `luma` does not reach
/// the luma sample of the last chroma column.
fn chroma_index_row<S: Simd, T: ReconSample>(
    simd: S,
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
        return Err(ReconError::BufferLengthMismatch {
            expected: needed,
            actual: luma.len(),
        });
    }
    let max_index = (1_i32 << bit_depth) - 1;
    if let (Some(chroma), Some(luma)) = (T::u8_slice(chroma), T::u8_slice(luma)) {
        chroma_index_lanes(simd, index, chroma, luma, sub_x, mix, max_index);
    } else if let (Some(chroma), Some(luma)) = (T::u16_slice(chroma), T::u16_slice(luma)) {
        chroma_index_lanes(simd, index, chroma, luma, sub_x, mix, max_index);
    }
    Ok(())
}

/// The last `N` of `values`, or all of them zero-padded when fewer: the
/// final group of a row that ends inside a group, overlapping the one before.
#[inline]
fn last_group<T: Copy + Default, const N: usize>(values: &[T]) -> [T; N] {
    values
        .last_chunk::<N>()
        .copied()
        .unwrap_or_else(|| crate::sample_range::zero_padded_group(values))
}

/// Stores the group `store` writes over the last `N` of `values`, or its low
/// lanes over all of them when fewer.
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

/// Samples a lane kernel loads and stores as `i16` lanes.
trait GrainLanes: Copy + Default {
    fn load16<S: Simd>(simd: S, samples: &[Self; 16]) -> i16x16<S>;
    fn load32<S: Simd>(simd: S, samples: &[Self; 32]) -> (i16x16<S>, i16x16<S>);
    /// Stores lanes already clamped to the sample range.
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

/// Lane-group [`chroma_index_row`] over a `luma` row that reaches the luma
/// sample of the last column. Indices are at most `max_index`, below `2^15`.
/// A row that ends inside a group, or whose odd luma width leaves the last
/// group without its final luma sample, ends on one more group over its last
/// 16 columns; a shorter row takes one padded group. That group repeats a
/// missing final luma sample, the clamp of § 7.21.7.5 `lumaNextX`.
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
            let (low, high) = L::load32(simd, pairs);
            let (even, odd) = low.deinterleave(high);
            (even + odd + 1) >> 1
        };
        let merge = |average: i16x16<S>, orig: &[L; 16]| {
            weights.map_or(average, |(weights, offset)| {
                let (low, high) = average.interleave(L::load16(simd, orig));
                let merge = |pairs: i16x16<S>| {
                    ((pairs.pairwise_dot_product(weights) >> 6) + offset).clamp(zero, max)
                };
                merge(low).narrow(merge(high))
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
    /// The bit depth less 8: the low noise bits [`add_noise_vector`] scales apart.
    extra_bits: u8,
}

/// Ensures `max` fits in the target sample storage `T`.
fn validate_noise_max<T: ReconSample>(max: i32) -> Result<()> {
    let value = u16::try_from(max).map_err(|_| ReconError::ArithmeticOverflow {
        context: "film grain sample maximum",
    })?;
    if value > T::MAX_VALUE {
        return Err(ReconError::SampleValueUnsupportedStorage {
            sample_type: T::TYPE_NAME,
            value,
            max: T::MAX_VALUE,
        });
    }
    Ok(())
}

/// Adds the scaled noise to one output row in place.
#[expect(
    clippy::inline_always,
    reason = "keep the row in the selected SIMD scope"
)]
#[inline(always)]
pub(crate) fn add_noise_row<S: Simd, T: ReconSample, const WIDE: bool>(
    simd: S,
    row: &mut [T],
    scale: &[i16],
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    validate_noise_max::<T>(params.max)?;
    if let Some(row) = T::u8_slice_mut(row) {
        add_noise_lanes::<_, _, WIDE>(simd, row, scale, noise, params);
    } else if let Some(row) = T::u16_slice_mut(row) {
        add_noise_lanes::<_, _, WIDE>(simd, row, scale, noise, params);
    }
    Ok(())
}

/// Adds grain using the same rounding and saturation for a half or full group.
/// The product stays in `i16` lanes: a scale is at most 255, and the noise of
/// a depth past 8 bits splits into its top 8 bits and its `extra_bits` low
/// bits, whose scaled parts sum to `Floor(scale * noise / 2^extra_bits)`. The
/// shift before the rounding keeps the last sum in `i16` too.
#[expect(clippy::inline_always, reason = "shared vector noise arithmetic")]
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

/// Lane-group [`add_noise_row`]. The wide backend processes all 32 samples
/// in the group together. A row that ends inside a group takes one more
/// group over its last 32 samples, or one padded group for a shorter row,
/// copied from the source samples before the full groups update theirs and
/// stored last: the samples both groups cover take the same value from each.
#[expect(
    clippy::inline_always,
    reason = "keep the row in the selected SIMD scope"
)]
#[inline(always)]
fn add_noise_lanes<S: Simd, L: GrainLanes, const WIDE: bool>(
    simd: S,
    row: &mut [L],
    scale: &[i16],
    noise: &[i16],
    params: NoiseParams,
) {
    splot_core::in_scope!(simd, {
        let group = |samples: &[L; 32], scale: &[i16; 32], noise: &[i16; 32]| {
            let (orig_low, orig_high) = L::load32(simd, samples);
            if WIDE {
                let orig = simd.combine_i16x16(orig_low, orig_high);
                let scale = i16x32::load_array_ref(simd, scale);
                let noise = i16x32::load_array_ref(simd, noise);
                simd.split_i16x32(add_noise_vector(simd, orig, scale, noise, params))
            } else {
                let split =
                    |values: &[i16; 32]| simd.split_i16x32(i16x32::load_array_ref(simd, values));
                let (scale_low, scale_high) = split(scale);
                let (noise_low, noise_high) = split(noise);
                (
                    add_noise_vector(simd, orig_low, scale_low, noise_low, params),
                    add_noise_vector(simd, orig_high, scale_high, noise_high, params),
                )
            }
        };
        let len = row.len().min(scale.len()).min(noise.len());
        let (row, scale, noise) = (&mut row[..len], &scale[..len], &noise[..len]);
        let tail = (!len.is_multiple_of(32))
            .then(|| (last_group(row), last_group(scale), last_group(noise)));
        for ((samples, scale), noise) in row
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .zip(scale.as_chunks::<32>().0)
            .zip(noise.as_chunks::<32>().0)
        {
            let (low, high) = group(samples, scale, noise);
            L::store32(low, high, samples);
        }
        if let Some((samples, scale, noise)) = tail {
            let (low, high) = group(&samples, &scale, &noise);
            store_last_group(row, |slot| L::store32(low, high, slot));
        }
    });
}

/// The § 7.21.7.5 vertical overlap of two noise rows, exact in `i16` lanes
/// since `|grain| <= 512` and the weights sum to at most 45.
fn blend_noise_row<S: Simd>(
    simd: S,
    output: &mut [i16],
    old: &[i16],
    new: &[i16],
    weights: [i16; 2],
    (grain_min, grain_max): (i32, i32),
) {
    splot_core::in_scope!(simd, {
        let len = output.len().min(old.len()).min(new.len());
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

const SCALING_LUT_LEN: usize = 257;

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
    if points.is_empty() {
        return;
    }
    let first_x = points[0].value.min(255) as usize;
    let first_y = points[0].scaling as i32;
    for value in lut[..256].iter_mut().take(first_x) {
        *value = first_y;
    }
    for pair in points.windows(2) {
        let start = pair[0];
        let end = pair[1];
        let start_x = start.value.min(255) as usize;
        let end_x = end.value.min(255) as usize;
        if end_x <= start_x {
            continue;
        }
        let delta_y = end.scaling as i32 - start.scaling as i32;
        let delta_x = (end_x - start_x) as i32;
        let delta = delta_y * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..(end_x - start_x) {
            lut[start_x + x] = start.scaling as i32 + (((x as i32) * delta + 32768) >> 16);
        }
    }
    let last = points[points.len() - 1];
    for value in lut[..256].iter_mut().skip(last.value.min(255) as usize) {
        *value = last.scaling as i32;
    }
    lut[256] = lut[255];
}

/// One § 7.21.7.5 `noiseStripe`: per plane `(lumaSize + 2) >> subY` rows of
/// `widths[plane]` samples, stored contiguously in `samples`.
struct Stripe {
    samples: Vec<i16>,
    offsets: [usize; 4],
    widths: [usize; 3],
    plane_count: usize,
}

impl Stripe {
    fn new(plane_widths: &[usize], luma_size: usize, sub_x: usize, sub_y: usize) -> Self {
        let mut offsets = [0; 4];
        let mut widths = [0; 3];
        let mut total = 0usize;
        for (plane, &width) in plane_widths.iter().enumerate() {
            let plane_sub_x = if plane > 0 { sub_x } else { 0 };
            let plane_sub_y = if plane > 0 { sub_y } else { 0 };
            let stripe_width = width + ((luma_size + 2) >> plane_sub_x) + 2;
            let stripe_height = (luma_size + 2) >> plane_sub_y;
            widths[plane] = stripe_width;
            offsets[plane] = total;
            total += stripe_width * stripe_height;
            offsets[plane + 1] = total;
        }
        Self {
            samples: vec![0; total],
            offsets,
            widths,
            plane_count: plane_widths.len(),
        }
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
    let mut rng = GrainRng::new(grain.grain_seed);
    let luma_rand = (luma_num * (luma_size >> 1)) >> 3;
    rng.register ^= (((luma_rand * 37 + 178) & 255) as u16) << 8;
    rng.register ^= ((luma_rand * 173 + 105) & 255) as u16;
    let step = luma_size >> 1;
    let half_width = geometry.widths[0].div_ceil(2);
    let block_size = usize::from(grain.model.film_grain_block_size);
    let mut block_x = 0usize;
    while block_x < half_width {
        let offset_y = (rng.get(9) * (3 - block_size)) >> 6;
        let _ = rng.get(1);
        let _ = rng.get(1);
        let _ = rng.get(1);
        let offset_x = (rng.get(9) * (3 - block_size)) >> 6;
        let _ = rng.get(1);
        let _ = rng.get(1);
        let _ = rng.get(1);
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
    let plane_sub_x = if plane > 0 { geometry.sub_x } else { 0 };
    let plane_sub_y = if plane > 0 { geometry.sub_y } else { 0 };
    let plane_offset_x = if plane_sub_x == 1 {
        6 + offset_x
    } else {
        9 + offset_x * 2
    };
    let plane_offset_y = if plane_sub_y == 1 {
        6 + offset_y
    } else {
        9 + offset_y * 2
    };
    let block_height = (luma_size + 2) >> plane_sub_y;
    let block_width = (luma_size + 2) >> plane_sub_x;
    let (template, template_width) = template_plane(templates, plane);
    let dst_col = if plane_sub_x == 0 {
        block_x * 2
    } else {
        block_x
    };
    let blended_cols = if !grain.model.overlap_flag || block_x == 0 {
        0
    } else if plane_sub_x == 0 {
        2
    } else {
        1
    };
    let block = GrainBlock {
        template,
        template_width,
        source: plane_offset_y * template_width + plane_offset_x,
        stripe_width: stripe.widths[plane],
        target: dst_col,
        rows: block_height,
        blend: match blended_cols {
            0 => &[],
            _ if plane_sub_x == 0 => &[[27, 17], [17, 27]],
            _ => &[[23, 22]],
        },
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

/// One grain block of a noise stripe: `rows` template rows from `source` to
/// stripe column `target`, the leading columns blended with what the
/// previous block left there.
struct GrainBlock<'a> {
    template: &'a [i16],
    template_width: usize,
    source: usize,
    stripe_width: usize,
    target: usize,
    rows: usize,
    /// `[old, new]` weights of the leading overlap columns, at most two.
    blend: &'static [[i16; 2]],
    range: (i16, i16),
}

impl GrainBlock<'_> {
    /// Copies the block with its § 7.21.7.5 width as a constant, so each row
    /// copy inlines. The overlap columns of a row are the leading lanes of
    /// one multiply-add over interleaved old and new samples: a lane past
    /// them takes weights `[0, 32]`, which return the new sample.
    #[inline]
    fn copy<S: Simd, const WIDTH: usize>(&self, simd: S, stripe: &mut [i16]) {
        splot_core::in_scope!(simd, {
            let mut weights = [0, 32, 0, 32, 0, 32, 0, 32];
            let (mut low, mut high) = ([i16::MIN; 8], [i16::MAX; 8]);
            for (col, pair) in self.blend.iter().enumerate().take(2) {
                [weights[2 * col], weights[2 * col + 1]] = *pair;
                (low[col], high[col]) = self.range;
            }
            let weights = i16x8::load_array(simd, weights);
            let (low, high) = (i16x8::load_array(simd, low), i16x8::load_array(simd, high));
            for row in 0..self.rows {
                let source = self.template.get(self.source + row * self.template_width..);
                let target = stripe.get_mut(self.target + row * self.stripe_width..);
                let (Some(source), Some(target)) = (
                    source.and_then(<[i16]>::first_chunk::<WIDTH>),
                    target.and_then(<[i16]>::first_chunk_mut::<WIDTH>),
                ) else {
                    return;
                };
                let blended = match (target.first_chunk::<8>(), source.first_chunk::<8>()) {
                    (Some(old), Some(new)) if !self.blend.is_empty() => {
                        let (old, new) =
                            (i16x8::load_array(simd, *old), i16x8::load_array(simd, *new));
                        let sums =
                            simd.pairwise_dot_product_i16x8(simd.zip_low_i16x8(old, new), weights);
                        let sums = (sums + 16) >> 5;
                        Some(simd.narrow_i32x4(sums, sums).max(low).min(high).to_array())
                    }
                    _ => None,
                };
                *target = *source;
                if let (Some([a, b, c, d, ..]), Some(head)) =
                    (blended, target.first_chunk_mut::<4>())
                {
                    *head = [a, b, c, d];
                }
            }
        });
    }
}

fn template_plane(templates: &GrainTemplates, plane: usize) -> (&[i16], usize) {
    match plane {
        0 => (&templates.y, LUMA_GRAIN_WIDTH),
        1 => (&templates.cb, templates.chroma_width),
        _ => (&templates.cr, templates.chroma_width),
    }
}

fn output_ranges(grain: &ActiveFilmGrain<'_>, bit_depth: u8) -> (i32, i32, i32) {
    if grain.model.clip_to_restricted_range {
        let min_value = 16 << (bit_depth - 8);
        let max_luma = 235 << (bit_depth - 8);
        let max_chroma = if grain.model.mc_identity {
            max_luma
        } else {
            240 << (bit_depth - 8)
        };
        (min_value, max_luma, max_chroma)
    } else {
        let max = (256 << (bit_depth - 8)) - 1;
        (0, max, max)
    }
}

fn stripe_count(height: usize, luma_size: usize) -> usize {
    let step = luma_size >> 1;
    let half_height = height.div_ceil(2);
    half_height.div_ceil(step)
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
    if shift == 0 {
        value
    } else {
        (value + (1_i32 << (shift - 1))) >> shift
    }
}

struct GrainRng {
    register: u16,
}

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
