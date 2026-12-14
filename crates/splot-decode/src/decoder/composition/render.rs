// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Segment placement, filtered plane staging, and Annex D.4/D.5 alpha blending.

use super::resample::{PlanCache, ResampleSample, resample_plane};
use super::{AtlasCompositionError as E, *};
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_recon::{AtlasAlphaRow, AtlasSample};

type Alpha<'a> = Option<(&'a AtlasMultistreamSegment, PictureSamples<'a>)>;

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } def_fns! { $($r)* } };
}
pub_structs! {
    pub(super) struct FilteredWork<'a> {
        pub filter: AtlasResamplingFilter, pub plans: &'a PlanCache,
        pub plane_temp: &'a mut Storage, pub alpha_plane: &'a mut Storage,
        pub scale_scratch: &'a mut Storage,
    }
}
pub(super) trait CanvasSample: AtlasSample {
    fn texture(plane: PictureSamples<'_>) -> Result<PlaneRef<'_, Self>>;
    fn output(plane: PlaneRef<'_, Self>) -> PictureSamples<'_>;
}
macro_rules! impl_canvas_sample {
    ($($ty:ty => $ok:ident / $err:ident;)+) => {$(
        impl CanvasSample for $ty {
            fn texture(plane: PictureSamples<'_>) -> Result<PlaneRef<'_, Self>> {
                match plane { PictureSamples::$ok(p) => Ok(p), PictureSamples::$err(_) => Err(E::IncompatibleFormat) }
            }
            fn output(plane: PlaneRef<'_, Self>) -> PictureSamples<'_> { PictureSamples::$ok(plane) }
        }
    )+};
}
impl_canvas_sample! { u8 => Eight / Ten; u16 => Ten / Eight; }

def_fns! {
    fn axis_alpha_span(tex: u32, mask: u32, len: u32, shift: u8, vis: u32) -> Option<(u32, u32)> => {
        let begin = mask.saturating_sub(tex).div_ceil(1 << shift).min(vis);
        let end = (u64::from(mask) + u64::from(len)).saturating_sub(u64::from(tex)).div_ceil(1 << shift).min(u64::from(vis)) as u32;
        (begin < end).then_some((begin, end))
    };
    pub(super) fn plane_has_alpha_overlap(tex: &AtlasMultistreamSegment, mask: &AtlasMultistreamSegment, ext: PlaneExtent) -> bool => axis_alpha_span(tex.top_left_pos_x, mask.top_left_pos_x, mask.width, ext.sx, ext.vis_w).is_some() && axis_alpha_span(tex.top_left_pos_y, mask.top_left_pos_y, mask.height, ext.sy, ext.vis_h).is_some();
    fn segment_uses_alpha(tex: &AtlasMultistreamSegment, mask: &AtlasMultistreamSegment, geo: Geometry) -> bool => [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().any(|id| { let ext = geo.plane_extent(tex, id); !ext.is_empty() && plane_has_alpha_overlap(tex, mask, ext) });
    fn resize_alpha['a, T: ResampleSample](mask: &AtlasMultistreamSegment, plane: PlaneRef<'a, T>, plans: &PlanCache, filter: AtlasResamplingFilter, alpha_plane: &'a mut Storage, scale_scratch: &mut Storage) -> Result<PictureSamples<'a>> => {
        let (width, height, rect) = (mask.width as usize, mask.height as usize, plane.visible_rect());
        if rect.width() == width && rect.height() == height { return Ok(T::output(plane)); }
        let buf = T::storage_slice(alpha_plane, width.checked_mul(height).ok_or(E::InvalidLayout)?)?;
        resample_plane(plans, filter, plane, buf, 0, 0, mask.width, mask.height, width, scale_scratch)?;
        Ok(T::output(PlaneRef::new(buf, width, PlaneRect::new(0, 0, width, height)?)?))
    };
    pub(super) fn background(rgb: Option<(u8, u8, u8)>, depth: BitDepth) -> [u16; 3] => {
        let (red, grn, blu) = rgb.unwrap_or((16, 16, 16));
        let (red, grn, blu) = (i64::from(red), i64::from(grn), i64::from(blu));
        let luma = 2126 * red + 7152 * grn + 722 * blu;
        let sc = 1 << (depth.bits() - 8);
        let rnd = |num: i64, den: i64| (num * sc + den / 2).div_euclid(den);
        let cb = 128 * sc + rnd((10_000 * blu - luma) * 224, 2 * 9278 * 219);
        let cr = 128 * sc + rnd((10_000 * red - luma) * 224, 2 * 7874 * 219);
        [rnd(luma, 10_000).clamp(16 * sc, 235 * sc) as u16, cb.clamp(16 * sc, 240 * sc) as u16, cr.clamp(16 * sc, 240 * sc) as u16]
    };
    pub(super) fn canvas['a, T: ResampleSample](backend: SimdBackend, storage: &'a mut [T], alpha_scratch: &mut Storage, info: &AtlasMultistreamInfo, frames: &[Option<&Picture>; 31], geometry: Geometry, mut work: Option<&mut FilteredWork<'_>>) -> Result<[PictureSamples<'a>; 3]> => {
        let (canvas, scratch) = storage.split_at_mut(geometry.samples);
        let (py, uv) = canvas.split_at_mut(geometry.size[0] as usize * geometry.size[1] as usize);
        let (pu, pv) = uv.split_at_mut(geometry.chroma[0] as usize * geometry.chroma[1] as usize);
        let mut planes = [py, pu, pv];
        for (data, color) in planes.iter_mut().zip(background(info.background, geometry.depth)) { data.fill(T::try_from_u16(color)?); }
        let mut alpha = None;
        for seg in &info.segments {
            let pic = frames.get(usize::from(seg.input_stream_id)).copied().flatten().ok_or(E::MissingPicture(seg.input_stream_id))?;
            if seg.alpha_segment_flag { alpha = Some((seg, pic.plane(PlaneId::Y).ok_or(E::IncompatibleFormat)?)); continue; }
            if let Some(work_ref) = work.as_deref_mut() {
                let prep = match alpha {
                    Some((mask, samples)) if segment_uses_alpha(seg, mask, geometry) => Some((mask, match samples {
                        PictureSamples::Eight(pl) => resize_alpha(mask, pl, work_ref.plans, work_ref.filter, work_ref.alpha_plane, work_ref.scale_scratch)?,
                        PictureSamples::Ten(pl) => resize_alpha(mask, pl, work_ref.plans, work_ref.filter, work_ref.alpha_plane, work_ref.scale_scratch)?,
                    })),
                    _ => None,
                };
                for (&plane, out) in [PlaneId::Y, PlaneId::U, PlaneId::V].iter().zip(planes.iter_mut()) {
                    let src = T::texture(pic.plane(plane).ok_or(E::IncompatibleFormat)?)?;
                    paint_filtered(backend, out, scratch, alpha_scratch, geometry, plane, seg, src, prep, work_ref.filter, work_ref.plans, work_ref.plane_temp, work_ref.scale_scratch)?;
                }
            } else {
                for (&plane, out) in [PlaneId::Y, PlaneId::U, PlaneId::V].iter().zip(planes.iter_mut()) {
                    let src = T::texture(pic.plane(plane).ok_or(E::IncompatibleFormat)?)?;
                    paint(backend, out, scratch, alpha_scratch, geometry, plane, seg, src, alpha)?;
                }
            }
            alpha = None;
        }
        let [py, pu, pv] = planes;
        let view = |samples: &'a [T], id| -> Result<PictureSamples<'a>> {
            let [width, height] = geometry.plane_size(id).map(|dim| dim as usize);
            Ok(T::output(PlaneRef::new(samples, width, PlaneRect::new(0, 0, width, height)?)?))
        };
        Ok([view(py, PlaneId::Y)?, view(pu, PlaneId::U)?, view(pv, PlaneId::V)?])
    };
    #[expect(clippy::too_many_arguments, reason = "filtered plane staging takes canvas, scratch, cached plans, and prepared alpha")]
    pub(super) fn paint_filtered[T: ResampleSample](backend: SimdBackend, canvas: &mut [T], scratch: &mut [T], alpha_scratch: &mut Storage, geometry: Geometry, plane: PlaneId, texture: &AtlasMultistreamSegment, source: PlaneRef<'_, T>, alpha: Alpha<'_>, filter: AtlasResamplingFilter, plans: &PlanCache, plane_temp: &mut Storage, scale_scratch: &mut Storage) -> Result<()> => {
        let ext = geometry.plane_extent(texture, plane);
        if ext.is_empty() { return Ok(()); }
        let rect = source.visible_rect();
        if rect.width() == ext.full_w as usize && rect.height() == ext.full_h as usize {
            return paint(backend, canvas, scratch, alpha_scratch, geometry, plane, texture, source, alpha);
        }
        let overlap = alpha.is_some_and(|(mask, _)| plane_has_alpha_overlap(texture, mask, ext));
        let (fw, fh) = (ext.full_w as usize, ext.full_h as usize);
        if !ext.needs_temp(overlap) {
            let (x0, y0) = ((texture.top_left_pos_x >> ext.sx) as usize, (texture.top_left_pos_y >> ext.sy) as usize);
            return resample_plane(plans, filter, source, canvas, x0, y0, ext.full_w, ext.full_h, geometry.plane_size(plane)[0] as usize, scale_scratch);
        }
        let temp = T::storage_slice(plane_temp, fw.checked_mul(fh).ok_or(E::InvalidLayout)?)?;
        resample_plane(plans, filter, source, temp, 0, 0, ext.full_w, ext.full_h, fw, scale_scratch)?;
        let resized = PlaneRef::new(temp, fw, PlaneRect::new(0, 0, fw, fh)?)?;
        paint(backend, canvas, scratch, alpha_scratch, geometry, plane, texture, resized, alpha)
    };
    #[expect(clippy::too_many_arguments, reason = "the plane, scratch, and two independent segment rectangles define Annex D.5")]
    pub(super) fn paint[T: AtlasSample](backend: SimdBackend, canvas: &mut [T], scratch: &mut [T], alpha_scratch: &mut Storage, geometry: Geometry, plane: PlaneId, texture: &AtlasMultistreamSegment, source: PlaneRef<'_, T>, alpha: Alpha<'_>) -> Result<()> => {
        let ext = geometry.plane_extent(texture, plane);
        if ext.is_empty() { return Ok(()); }
        let (x0, y0, stride) = (texture.top_left_pos_x >> ext.sx, texture.top_left_pos_y >> ext.sy, geometry.plane_size(plane)[0] as usize);
        let alpha_span = alpha.and_then(|(mask, samples)| {
            let (begin, end) = axis_alpha_span(texture.top_left_pos_x, mask.top_left_pos_x, mask.width, ext.sx, ext.vis_w)?;
            Some((mask, samples, begin, end, texture.top_left_pos_x + (begin << ext.sx) - mask.top_left_pos_x))
        });
        for y in 0..ext.vis_h {
            let off = (y + y0) as usize * stride + x0 as usize;
            let dest = &mut canvas[off..off + ext.vis_w as usize];
            let src = row(source, y, ext.full_h);
            let overlap = alpha_span.and_then(|(mask, samples, begin, end, ax)| {
                let ay = (texture.top_left_pos_y + (y << ext.sy)).checked_sub(mask.top_left_pos_y)?;
                (ay < mask.height).then_some((mask, samples, begin, end, ax, ay))
            });
            if let Some((mask, samples, begin, end, ax, ay)) = overlap {
                let (start, len) = (begin as usize, (end - begin) as usize);
                let (before, tail) = dest.split_at_mut(start);
                let (inside, after) = tail.split_at_mut(len);
                T::nearest_atlas_row(backend, before, src, ext.full_w, 0, false)?;
                T::nearest_atlas_row(backend, after, src, ext.full_w, end, false)?;
                let tex_row = if src.len() == ext.full_w as usize { &src[start..start + len] } else {
                    let buf = &mut scratch[..len];
                    T::nearest_atlas_row(backend, buf, src, ext.full_w, begin, false)?;
                    buf
                };
                let weights = alpha_weights(backend, samples, mask, (ax, ay), len, ext.sx != 0, alpha_scratch)?;
                T::blend_atlas_row(backend, inside, tex_row, weights)?;
            } else {
                T::nearest_atlas_row(backend, dest, src, ext.full_w, 0, false)?;
            }
        }
        Ok(())
    };
    fn row[T: splot_recon::ReconSample](plane: PlaneRef<'_, T>, out_y: u32, target_h: u32) -> &[T] => {
        let rect = plane.visible_rect();
        let sy = u64::from(out_y) * rect.height() as u64 / u64::from(target_h);
        let off = (rect.y() + sy as usize) * plane.stride_samples() + rect.x();
        &plane.samples()[off..off + rect.width()]
    };
    fn alpha_weights['a](backend: SimdBackend, samples: PictureSamples<'a>, mask: &AtlasMultistreamSegment, pos: (u32, u32), len: usize, sub_x: bool, scratch: &'a mut Storage) -> Result<AtlasAlphaRow<'a>> => match samples {
        PictureSamples::Eight(pl) => Ok(AtlasAlphaRow::Eight(extract_alpha_row(backend, pl, mask, pos, len, sub_x, scratch)?)),
        PictureSamples::Ten(pl) => Ok(AtlasAlphaRow::Ten(extract_alpha_row(backend, pl, mask, pos, len, sub_x, scratch)?)),
    };
    fn extract_alpha_row['a, A: ResampleSample](backend: SimdBackend, plane: PlaneRef<'a, A>, mask: &AtlasMultistreamSegment, (ax, ay): (u32, u32), len: usize, sub_x: bool, scratch: &'a mut Storage) -> Result<&'a [A]> => {
        let src = row(plane, ay, mask.height);
        if src.len() == mask.width as usize && !sub_x { Ok(&src[ax as usize..ax as usize + len]) } else {
            let buf = A::storage_slice(scratch, len)?;
            A::nearest_atlas_row(backend, buf, src, mask.width, ax, sub_x)?;
            Ok(buf)
        }
    };
}
