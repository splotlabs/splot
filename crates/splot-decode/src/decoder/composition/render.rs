// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Segment placement, filtered plane staging, and Annex D.4/D.5 alpha blending.

use super::resample::{PlanCache, ResampleSample, resample_plane};
use super::*;
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_recon::{AtlasAlphaRow, AtlasSample};

pub(super) struct FilteredWork<'a> {
    pub filter: AtlasResamplingFilter,
    pub plans: &'a PlanCache,
    pub plane_temp: &'a mut Storage,
    pub alpha_plane: &'a mut Storage,
    pub scale_scratch: &'a mut Storage,
}

fn alpha_x_span(
    texture: &AtlasMultistreamSegment,
    mask: &AtlasMultistreamSegment,
    ext: PlaneExtent,
) -> Option<(u32, u32)> {
    let begin = mask
        .top_left_pos_x
        .saturating_sub(texture.top_left_pos_x)
        .div_ceil(1 << ext.sx)
        .min(ext.vis_w);
    let end = (u64::from(mask.top_left_pos_x) + u64::from(mask.width))
        .saturating_sub(u64::from(texture.top_left_pos_x))
        .div_ceil(1 << ext.sx)
        .min(u64::from(ext.vis_w)) as u32;
    (begin < end).then_some((begin, end))
}

pub(super) fn plane_has_alpha_overlap(
    texture: &AtlasMultistreamSegment,
    mask: &AtlasMultistreamSegment,
    ext: PlaneExtent,
) -> bool {
    if alpha_x_span(texture, mask, ext).is_none() {
        return false;
    }
    let begin_y = mask
        .top_left_pos_y
        .saturating_sub(texture.top_left_pos_y)
        .div_ceil(1 << ext.sy)
        .min(ext.vis_h);
    let end_y = (u64::from(mask.top_left_pos_y) + u64::from(mask.height))
        .saturating_sub(u64::from(texture.top_left_pos_y))
        .div_ceil(1 << ext.sy)
        .min(u64::from(ext.vis_h)) as u32;
    begin_y < end_y
}

fn segment_uses_alpha(
    texture: &AtlasMultistreamSegment,
    mask: &AtlasMultistreamSegment,
    geometry: Geometry,
) -> bool {
    [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().any(|id| {
        let ext = geometry.plane_extent(texture, id);
        !ext.is_empty() && plane_has_alpha_overlap(texture, mask, ext)
    })
}

fn resize_alpha_plane<'a, T: ResampleSample>(
    mask: &AtlasMultistreamSegment,
    plane: PlaneRef<'a, T>,
    plans: &PlanCache,
    filter: AtlasResamplingFilter,
    alpha_plane: &'a mut Storage,
    scale_scratch: &mut Storage,
) -> Result<PictureSamples<'a>> {
    let w = mask.width as usize;
    let h = mask.height as usize;
    let rect = plane.visible_rect();
    if rect.width() == w && rect.height() == h {
        return Ok(T::output(plane));
    }
    let len = w
        .checked_mul(h)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let buf = T::storage_slice(alpha_plane, len)?;
    resample_plane(
        plans,
        filter,
        plane,
        buf,
        0,
        0,
        mask.width,
        mask.height,
        w,
        scale_scratch,
    )?;
    Ok(T::output(PlaneRef::new(
        buf,
        w,
        PlaneRect::new(0, 0, w, h)?,
    )?))
}

fn prepare_alpha_samples<'a>(
    mask: &AtlasMultistreamSegment,
    samples: PictureSamples<'a>,
    plans: &PlanCache,
    filter: AtlasResamplingFilter,
    alpha_plane: &'a mut Storage,
    scale_scratch: &mut Storage,
) -> Result<PictureSamples<'a>> {
    match samples {
        PictureSamples::Eight(plane) => {
            resize_alpha_plane(mask, plane, plans, filter, alpha_plane, scale_scratch)
        }
        PictureSamples::Ten(plane) => {
            resize_alpha_plane(mask, plane, plans, filter, alpha_plane, scale_scratch)
        }
    }
}

pub(super) trait CanvasSample: AtlasSample {
    fn texture(plane: PictureSamples<'_>) -> Result<PlaneRef<'_, Self>>;
    fn output(plane: PlaneRef<'_, Self>) -> PictureSamples<'_>;
}
impl CanvasSample for u8 {
    fn texture(plane: PictureSamples<'_>) -> Result<PlaneRef<'_, Self>> {
        match plane {
            PictureSamples::Eight(p) => Ok(p),
            PictureSamples::Ten(_) => Err(AtlasCompositionError::IncompatibleFormat),
        }
    }
    fn output(plane: PlaneRef<'_, Self>) -> PictureSamples<'_> {
        PictureSamples::Eight(plane)
    }
}
impl CanvasSample for u16 {
    fn texture(plane: PictureSamples<'_>) -> Result<PlaneRef<'_, Self>> {
        match plane {
            PictureSamples::Ten(p) => Ok(p),
            PictureSamples::Eight(_) => Err(AtlasCompositionError::IncompatibleFormat),
        }
    }
    fn output(plane: PlaneRef<'_, Self>) -> PictureSamples<'_> {
        PictureSamples::Ten(plane)
    }
}

pub(super) fn background(rgb: Option<(u8, u8, u8)>, depth: BitDepth) -> [u16; 3] {
    let (r, g, b) = rgb.unwrap_or((16, 16, 16));
    let (r, g, b) = (i64::from(r), i64::from(g), i64::from(b));
    let y = 2126 * r + 7152 * g + 722 * b;
    let scale = 1 << (depth.bits() - 8);
    let round = |n: i64, d: i64| (n * scale + d / 2).div_euclid(d);
    let cb = 128 * scale + round((10_000 * b - y) * 224, 2 * 9278 * 219);
    let cr = 128 * scale + round((10_000 * r - y) * 224, 2 * 7874 * 219);
    [
        round(y, 10_000).clamp(16 * scale, 235 * scale) as u16,
        cb.clamp(16 * scale, 240 * scale) as u16,
        cr.clamp(16 * scale, 240 * scale) as u16,
    ]
}

pub(super) fn canvas<'a, T: ResampleSample>(
    backend: SimdBackend,
    storage: &'a mut [T],
    alpha_scratch: &mut Storage,
    info: &AtlasMultistreamInfo,
    frames: &[Option<&Picture>; 31],
    geometry: Geometry,
    mut work: Option<&mut FilteredWork<'_>>,
) -> Result<[PictureSamples<'a>; 3]> {
    let (canvas, scratch) = storage.split_at_mut(geometry.samples);
    let y_len = geometry.size[0] as usize * geometry.size[1] as usize;
    let uv_len = geometry.chroma[0] as usize * geometry.chroma[1] as usize;
    let (y, uv) = canvas.split_at_mut(y_len);
    let (u, v) = uv.split_at_mut(uv_len);
    let mut planes = [y, u, v];
    let background = background(info.background, geometry.depth);
    for (data, color) in planes.iter_mut().zip(background) {
        data.fill(T::try_from_u16(color)?);
    }
    let mut alpha = None;
    for segment in &info.segments {
        let picture = frames
            .get(usize::from(segment.input_stream_id))
            .copied()
            .flatten()
            .ok_or(AtlasCompositionError::MissingPicture(
                segment.input_stream_id,
            ))?;
        if segment.alpha_segment_flag {
            alpha = Some((
                segment,
                picture
                    .plane(PlaneId::Y)
                    .ok_or(AtlasCompositionError::IncompatibleFormat)?,
            ));
            continue;
        }
        if let Some(work) = work.as_deref_mut() {
            let prepared_alpha = match alpha {
                Some((mask, samples)) if segment_uses_alpha(segment, mask, geometry) => {
                    let resized = prepare_alpha_samples(
                        mask,
                        samples,
                        work.plans,
                        work.filter,
                        work.alpha_plane,
                        work.scale_scratch,
                    )?;
                    Some((mask, resized))
                }
                _ => None,
            };
            for (&id, out) in [PlaneId::Y, PlaneId::U, PlaneId::V]
                .iter()
                .zip(planes.iter_mut())
            {
                let source = picture
                    .plane(id)
                    .ok_or(AtlasCompositionError::IncompatibleFormat)?;
                paint_filtered(
                    backend,
                    out,
                    scratch,
                    alpha_scratch,
                    geometry,
                    id,
                    segment,
                    T::texture(source)?,
                    prepared_alpha,
                    work.filter,
                    work.plans,
                    work.plane_temp,
                    work.scale_scratch,
                )?;
            }
        } else {
            for (&id, out) in [PlaneId::Y, PlaneId::U, PlaneId::V]
                .iter()
                .zip(planes.iter_mut())
            {
                let source = picture
                    .plane(id)
                    .ok_or(AtlasCompositionError::IncompatibleFormat)?;
                paint(
                    backend,
                    out,
                    scratch,
                    alpha_scratch,
                    geometry,
                    id,
                    segment,
                    T::texture(source)?,
                    alpha,
                )?;
            }
        }
        alpha = None;
    }
    let [y, u, v] = planes;
    let view = |samples: &'a [T], id| -> Result<PictureSamples<'a>> {
        let [width, height] = geometry.plane_size(id).map(|x| x as usize);
        Ok(T::output(PlaneRef::new(
            samples,
            width,
            PlaneRect::new(0, 0, width, height)?,
        )?))
    };
    Ok([
        view(y, PlaneId::Y)?,
        view(u, PlaneId::U)?,
        view(v, PlaneId::V)?,
    ])
}

#[expect(
    clippy::too_many_arguments,
    reason = "filtered plane staging takes canvas, scratch, cached plans, and prepared alpha"
)]
pub(super) fn paint_filtered<T: ResampleSample>(
    backend: SimdBackend,
    canvas: &mut [T],
    scratch: &mut [T],
    alpha_scratch: &mut Storage,
    geometry: Geometry,
    plane: PlaneId,
    texture: &AtlasMultistreamSegment,
    source: PlaneRef<'_, T>,
    alpha: Option<(&AtlasMultistreamSegment, PictureSamples<'_>)>,
    filter: AtlasResamplingFilter,
    plans: &PlanCache,
    plane_temp: &mut Storage,
    scale_scratch: &mut Storage,
) -> Result<()> {
    let ext = geometry.plane_extent(texture, plane);
    if ext.is_empty() {
        return Ok(());
    }
    let rect = source.visible_rect();
    if rect.width() == ext.full_w as usize && rect.height() == ext.full_h as usize {
        return paint(
            backend,
            canvas,
            scratch,
            alpha_scratch,
            geometry,
            plane,
            texture,
            source,
            alpha,
        );
    }
    let has_overlap = alpha.is_some_and(|(mask, _)| plane_has_alpha_overlap(texture, mask, ext));
    if !ext.needs_temp(has_overlap) {
        let x0 = (texture.top_left_pos_x >> ext.sx) as usize;
        let y0 = (texture.top_left_pos_y >> ext.sy) as usize;
        let stride = geometry.plane_size(plane)[0] as usize;
        return resample_plane(
            plans,
            filter,
            source,
            canvas,
            x0,
            y0,
            ext.full_w,
            ext.full_h,
            stride,
            scale_scratch,
        );
    }
    let fw = ext.full_w as usize;
    let fh = ext.full_h as usize;
    let len = fw
        .checked_mul(fh)
        .ok_or(AtlasCompositionError::InvalidLayout)?;
    let temp = T::storage_slice(plane_temp, len)?;
    resample_plane(
        plans,
        filter,
        source,
        temp,
        0,
        0,
        ext.full_w,
        ext.full_h,
        fw,
        scale_scratch,
    )?;
    let resized = PlaneRef::new(temp, fw, PlaneRect::new(0, 0, fw, fh)?)?;
    paint(
        backend,
        canvas,
        scratch,
        alpha_scratch,
        geometry,
        plane,
        texture,
        resized,
        alpha,
    )
}

fn row<T: splot_recon::ReconSample>(
    plane: PlaneRef<'_, T>,
    out_y: u32,
    target_height: u32,
) -> &[T] {
    let rect = plane.visible_rect();
    let source_y = u64::from(out_y) * rect.height() as u64 / u64::from(target_height);
    let offset = (rect.y() + source_y as usize) * plane.stride_samples() + rect.x();
    &plane.samples()[offset..offset + rect.width()]
}

#[expect(
    clippy::too_many_arguments,
    reason = "the plane, scratch, and two independent segment rectangles define Annex D.5"
)]
pub(super) fn paint<T: AtlasSample>(
    backend: SimdBackend,
    canvas: &mut [T],
    scratch: &mut [T],
    alpha_scratch: &mut Storage,
    geometry: Geometry,
    plane: PlaneId,
    texture: &AtlasMultistreamSegment,
    source: PlaneRef<'_, T>,
    alpha: Option<(&AtlasMultistreamSegment, PictureSamples<'_>)>,
) -> Result<()> {
    let ext = geometry.plane_extent(texture, plane);
    if ext.is_empty() {
        return Ok(());
    }
    let x0 = texture.top_left_pos_x >> ext.sx;
    let y0 = texture.top_left_pos_y >> ext.sy;
    let stride = geometry.plane_size(plane)[0] as usize;
    let alpha_span = alpha.and_then(|(mask, samples)| {
        let (begin, end) = alpha_x_span(texture, mask, ext)?;
        let ax = texture.top_left_pos_x + (begin << ext.sx) - mask.top_left_pos_x;
        Some((mask, samples, begin, end, ax))
    });
    for y in 0..ext.vis_h {
        let offset = (y + y0) as usize * stride + x0 as usize;
        let dest = &mut canvas[offset..offset + ext.vis_w as usize];
        let src = row(source, y, ext.full_h);
        let overlap = alpha_span.and_then(|(mask, samples, begin, end, ax)| {
            let global_y = texture.top_left_pos_y + (y << ext.sy);
            let ay = global_y.checked_sub(mask.top_left_pos_y)?;
            (ay < mask.height).then_some((mask, samples, begin, end, ax, ay))
        });
        if let Some((mask, samples, begin, end, ax, ay)) = overlap {
            let start = begin as usize;
            let length = (end - begin) as usize;
            let (before, tail) = dest.split_at_mut(start);
            let (inside, after) = tail.split_at_mut(length);
            T::nearest_atlas_row(backend, before, src, ext.full_w, 0, false)?;
            T::nearest_atlas_row(backend, after, src, ext.full_w, end, false)?;
            let texture_row = if src.len() == ext.full_w as usize {
                &src[start..start + length]
            } else {
                let row_buf = &mut scratch[..length];
                T::nearest_atlas_row(backend, row_buf, src, ext.full_w, begin, false)?;
                row_buf
            };
            let weights = match samples {
                PictureSamples::Eight(p) => {
                    let alpha_src = row(p, ay, mask.height);
                    if alpha_src.len() == mask.width as usize && ext.sx == 0 {
                        AtlasAlphaRow::Eight(&alpha_src[ax as usize..ax as usize + length])
                    } else {
                        let buf = alpha_scratch.eight(length)?;
                        u8::nearest_atlas_row(
                            backend,
                            buf,
                            alpha_src,
                            mask.width,
                            ax,
                            ext.sx != 0,
                        )?;
                        AtlasAlphaRow::Eight(buf)
                    }
                }
                PictureSamples::Ten(p) => {
                    let alpha_src = row(p, ay, mask.height);
                    if alpha_src.len() == mask.width as usize && ext.sx == 0 {
                        AtlasAlphaRow::Ten(&alpha_src[ax as usize..ax as usize + length])
                    } else {
                        let buf = alpha_scratch.ten(length)?;
                        u16::nearest_atlas_row(
                            backend,
                            buf,
                            alpha_src,
                            mask.width,
                            ax,
                            ext.sx != 0,
                        )?;
                        AtlasAlphaRow::Ten(buf)
                    }
                }
            };
            T::blend_atlas_row(backend, inside, texture_row, weights)?;
        } else {
            T::nearest_atlas_row(backend, dest, src, ext.full_w, 0, false)?;
        }
    }
    Ok(())
}
