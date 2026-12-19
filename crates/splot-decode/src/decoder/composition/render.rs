// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Segment placement, filtered plane staging, and Annex D.4/D.5 alpha blending.

use super::resample::{PlanCache, ResampleSample, resample_plane};
use super::{AtlasCompositionError as E, *};
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_recon::{AtlasAlphaRow, AtlasSample, ReconSample};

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
pub(super) enum CanvasBufMut<'a> {
    Eight(&'a mut [u8]),
    Ten(&'a mut [u16]),
}

impl<'a> CanvasBufMut<'a> {
    def_fns! {
        fn split_at_mut(self, mid: usize) -> (Self, Self) => match self { Self::Eight(s) => { let (a, b) = s.split_at_mut(mid); (Self::Eight(a), Self::Eight(b)) } Self::Ten(s) => { let (a, b) = s.split_at_mut(mid); (Self::Ten(a), Self::Ten(b)) } };
        fn reborrow(&mut self) -> CanvasBufMut<'_> => match self { Self::Eight(s) => CanvasBufMut::Eight(s), Self::Ten(s) => CanvasBufMut::Ten(s) };
        fn fill_u16(&mut self, color: u16) -> Result<()> => match self { Self::Eight(s) => { s.fill(u8::try_from_u16(color)?); Ok(()) } Self::Ten(s) => { s.fill(u16::try_from_u16(color)?); Ok(()) } };
        fn into_plane(self, [w, h]: [usize; 2]) -> Result<PictureSamples<'a>> => {
            let rect = PlaneRect::new(0, 0, w, h)?;
            Ok(match self { Self::Eight(s) => PictureSamples::Eight(PlaneRef::new(s, w, rect)?), Self::Ten(s) => PictureSamples::Ten(PlaneRef::new(s, w, rect)?) })
        };
    }
}

def_fns! {
    fn axis_alpha_span(tex: u32, mask: u32, len: u32, shift: u8, vis: u32) -> Option<(u32, u32)> => {
        let begin = mask.saturating_sub(tex).div_ceil(1 << shift).min(vis);
        let end = (u64::from(mask) + u64::from(len)).saturating_sub(u64::from(tex)).div_ceil(1 << shift).min(u64::from(vis)) as u32;
        (begin < end).then_some((begin, end))
    };
    pub(super) fn plane_has_alpha_overlap(tex: &AtlasMultistreamSegment, mask: &AtlasMultistreamSegment, ext: PlaneExtent) -> bool => axis_alpha_span(tex.top_left_pos_x, mask.top_left_pos_x, mask.width, ext.sx, ext.vis_w).is_some() && axis_alpha_span(tex.top_left_pos_y, mask.top_left_pos_y, mask.height, ext.sy, ext.vis_h).is_some();
    fn segment_uses_alpha(tex: &AtlasMultistreamSegment, mask: &AtlasMultistreamSegment, geo: Geometry) -> bool => [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().any(|id| { let ext = geo.plane_extent(tex, id); !ext.is_empty() && plane_has_alpha_overlap(tex, mask, ext) });
    pub(super) fn visible_rect(samples: PictureSamples<'_>) -> PlaneRect => match samples { PictureSamples::Eight(p) => p.visible_rect(), PictureSamples::Ten(p) => p.visible_rect() };
    #[expect(clippy::too_many_arguments)]
    fn resample_samples(plans: &PlanCache, filter: AtlasResamplingFilter, source: PictureSamples<'_>, dest: CanvasBufMut<'_>, pos: (usize, usize), full: (u32, u32), stride: usize, scratch: &mut Storage) -> Result<()> => match (source, dest) {
        (PictureSamples::Eight(s), CanvasBufMut::Eight(d)) => resample_plane(plans, filter, s, d, pos.0, pos.1, full.0, full.1, stride, scratch),
        (PictureSamples::Ten(s), CanvasBufMut::Ten(d)) => resample_plane(plans, filter, s, d, pos.0, pos.1, full.0, full.1, stride, scratch),
        _ => Err(E::IncompatibleFormat),
    };
    fn resize_alpha['a](mask: &AtlasMultistreamSegment, samples: PictureSamples<'a>, plans: &PlanCache, filter: AtlasResamplingFilter, alpha_plane: &'a mut Storage, scale_scratch: &mut Storage) -> Result<PictureSamples<'a>> => {
        let (width, height, rect) = (mask.width as usize, mask.height as usize, visible_rect(samples));
        if rect.width() == width && rect.height() == height { return Ok(samples); }
        let len = width.checked_mul(height).ok_or(E::InvalidLayout)?;
        let mut buf = match samples { PictureSamples::Eight(_) => CanvasBufMut::Eight(alpha_plane.eight(len)?), PictureSamples::Ten(_) => CanvasBufMut::Ten(alpha_plane.ten(len)?) };
        resample_samples(plans, filter, samples, buf.reborrow(), (0, 0), (mask.width, mask.height), width, scale_scratch)?;
        buf.into_plane([width, height])
    };
    pub(super) fn background(rgb: Option<(u8, u8, u8)>, depth: BitDepth) -> [u16; 3] => {
        let ((red, grn, blu), sc) = (rgb.unwrap_or((16, 16, 16)), 1 << (depth.bits() - 8));
        let (red, grn, blu) = (i64::from(red), i64::from(grn), i64::from(blu));
        let (luma, rnd) = (2126 * red + 7152 * grn + 722 * blu, |num: i64, den: i64| (num * sc + den / 2).div_euclid(den));
        let (cb, cr) = (128 * sc + rnd((10_000 * blu - luma) * 224, 2 * 9278 * 219), 128 * sc + rnd((10_000 * red - luma) * 224, 2 * 7874 * 219));
        [rnd(luma, 10_000).clamp(16 * sc, 235 * sc) as u16, cb.clamp(16 * sc, 240 * sc) as u16, cr.clamp(16 * sc, 240 * sc) as u16]
    };
    pub(super) fn canvas['a](backend: SimdBackend, storage: CanvasBufMut<'a>, alpha_scratch: &mut Storage, info: &AtlasMultistreamInfo, frames: &[Option<&Picture>; 31], geometry: Geometry, mut work: Option<&mut FilteredWork<'_>>) -> Result<[PictureSamples<'a>; 3]> => {
        let (canvas, mut scratch) = storage.split_at_mut(geometry.samples);
        let (py, uv) = canvas.split_at_mut(geometry.size[0] as usize * geometry.size[1] as usize);
        let (pu, pv) = uv.split_at_mut(geometry.chroma[0] as usize * geometry.chroma[1] as usize);
        let mut planes = [py, pu, pv];
        for (data, color) in planes.iter_mut().zip(background(info.background, geometry.depth)) { data.fill_u16(color)?; }
        let mut alpha = None;
        for seg in &info.segments {
            let pic = frames.get(usize::from(seg.input_stream_id)).copied().flatten().ok_or(E::MissingPicture(seg.input_stream_id))?;
            if seg.alpha_segment_flag { alpha = Some((seg, pic.plane(PlaneId::Y).ok_or(E::IncompatibleFormat)?)); continue; }
            if let Some(work_ref) = work.as_deref_mut() {
                let prep = match alpha { Some((mask, samples)) if segment_uses_alpha(seg, mask, geometry) => Some((mask, resize_alpha(mask, samples, work_ref.plans, work_ref.filter, work_ref.alpha_plane, work_ref.scale_scratch)?)), _ => None };
                for (&plane, out) in [PlaneId::Y, PlaneId::U, PlaneId::V].iter().zip(planes.iter_mut()) {
                    paint_filtered(backend, out.reborrow(), scratch.reborrow(), alpha_scratch, geometry, plane, seg, pic.plane(plane).ok_or(E::IncompatibleFormat)?, prep, work_ref.filter, work_ref.plans, work_ref.plane_temp, work_ref.scale_scratch)?;
                }
            } else {
                for (&plane, out) in [PlaneId::Y, PlaneId::U, PlaneId::V].iter().zip(planes.iter_mut()) {
                    paint(backend, out.reborrow(), scratch.reborrow(), alpha_scratch, geometry, plane, seg, pic.plane(plane).ok_or(E::IncompatibleFormat)?, alpha)?;
                }
            }
            alpha = None;
        }
        let [py, pu, pv] = planes;
        Ok([py.into_plane(geometry.plane_size(PlaneId::Y).map(|d| d as usize))?, pu.into_plane(geometry.plane_size(PlaneId::U).map(|d| d as usize))?, pv.into_plane(geometry.plane_size(PlaneId::V).map(|d| d as usize))?])
    };
    #[expect(clippy::too_many_arguments, reason = "filtered plane staging takes canvas, scratch, cached plans, and prepared alpha")]
    pub(super) fn paint_filtered(backend: SimdBackend, mut canvas: CanvasBufMut<'_>, scratch: CanvasBufMut<'_>, alpha_scratch: &mut Storage, geometry: Geometry, plane: PlaneId, texture: &AtlasMultistreamSegment, source: PictureSamples<'_>, alpha: Alpha<'_>, filter: AtlasResamplingFilter, plans: &PlanCache, plane_temp: &mut Storage, scale_scratch: &mut Storage) -> Result<()> => {
        let ext = geometry.plane_extent(texture, plane);
        if ext.is_empty() { return Ok(()); }
        let rect = visible_rect(source);
        if rect.width() == ext.full_w as usize && rect.height() == ext.full_h as usize { return paint(backend, canvas, scratch, alpha_scratch, geometry, plane, texture, source, alpha); }
        let (overlap, (fw, fh)) = (alpha.is_some_and(|(mask, _)| plane_has_alpha_overlap(texture, mask, ext)), (ext.full_w as usize, ext.full_h as usize));
        if !ext.needs_temp(overlap) { return resample_samples(plans, filter, source, canvas, ((texture.top_left_pos_x >> ext.sx) as usize, (texture.top_left_pos_y >> ext.sy) as usize), (ext.full_w, ext.full_h), geometry.plane_size(plane)[0] as usize, scale_scratch); }
        let len = fw.checked_mul(fh).ok_or(E::InvalidLayout)?;
        let mut temp = match canvas { CanvasBufMut::Eight(_) => CanvasBufMut::Eight(plane_temp.eight(len)?), CanvasBufMut::Ten(_) => CanvasBufMut::Ten(plane_temp.ten(len)?) };
        resample_samples(plans, filter, source, temp.reborrow(), (0, 0), (ext.full_w, ext.full_h), fw, scale_scratch)?;
        paint(backend, canvas.reborrow(), scratch, alpha_scratch, geometry, plane, texture, temp.into_plane([fw, fh])?, alpha)
    };
    #[expect(clippy::too_many_arguments, reason = "the plane, scratch, and two independent segment rectangles define Annex D.5")]
    pub(super) fn paint(backend: SimdBackend, mut canvas: CanvasBufMut<'_>, mut scratch: CanvasBufMut<'_>, alpha_scratch: &mut Storage, geometry: Geometry, plane: PlaneId, texture: &AtlasMultistreamSegment, source: PictureSamples<'_>, alpha: Alpha<'_>) -> Result<()> => {
        let ext = geometry.plane_extent(texture, plane);
        if ext.is_empty() { return Ok(()); }
        let (x0, y0, stride) = (texture.top_left_pos_x >> ext.sx, texture.top_left_pos_y >> ext.sy, geometry.plane_size(plane)[0] as usize);
        let alpha_span = alpha.and_then(|(mask, samples)| { let (begin, end) = axis_alpha_span(texture.top_left_pos_x, mask.top_left_pos_x, mask.width, ext.sx, ext.vis_w)?; Some((mask, samples, begin, end, texture.top_left_pos_x + (begin << ext.sx) - mask.top_left_pos_x)) });
        for y in 0..ext.vis_h {
            let off = (y + y0) as usize * stride + x0 as usize;
            let overlap = alpha_span.and_then(|(mask, samples, begin, end, ax)| { let ay = (texture.top_left_pos_y + (y << ext.sy)).checked_sub(mask.top_left_pos_y)?; (ay < mask.height).then_some((mask, samples, begin, end, ax, ay)) });
            let weights = overlap.map(|(mask, samples, begin, end, ax, ay)| Ok::<_, E>((begin, end, alpha_weights(backend, samples, mask, (ax, ay), (end - begin) as usize, ext.sx != 0, alpha_scratch)?))).transpose()?;
            match (&mut canvas, &mut scratch, source) {
                (CanvasBufMut::Eight(c), CanvasBufMut::Eight(sc), PictureSamples::Eight(s)) => paint_row(backend, &mut c[off..off + ext.vis_w as usize], sc, row(s, y, ext.full_h), ext.full_w, weights)?,
                (CanvasBufMut::Ten(c), CanvasBufMut::Ten(sc), PictureSamples::Ten(s)) => paint_row(backend, &mut c[off..off + ext.vis_w as usize], sc, row(s, y, ext.full_h), ext.full_w, weights)?,
                _ => return Err(E::IncompatibleFormat),
            }
        }
        Ok(())
    };
    fn paint_row[T: AtlasSample](backend: SimdBackend, dest: &mut [T], scratch: &mut [T], src: &[T], full_w: u32, overlap: Option<(u32, u32, AtlasAlphaRow<'_>)>) -> Result<()> => {
        let Some((begin, end, weights)) = overlap else { T::nearest_atlas_row(backend, dest, src, full_w, 0, false)?; return Ok(()); };
        let ((start, len), (before, tail)) = ((begin as usize, (end - begin) as usize), dest.split_at_mut(begin as usize));
        let (inside, after) = tail.split_at_mut(len);
        T::nearest_atlas_row(backend, before, src, full_w, 0, false)?;
        T::nearest_atlas_row(backend, after, src, full_w, end, false)?;
        let tex_row = if src.len() == full_w as usize { &src[start..start + len] } else { let buf = &mut scratch[..len]; T::nearest_atlas_row(backend, buf, src, full_w, begin, false)?; buf };
        T::blend_atlas_row(backend, inside, tex_row, weights)?;
        Ok(())
    };
    fn row[T: splot_recon::ReconSample](plane: PlaneRef<'_, T>, out_y: u32, target_h: u32) -> &[T] => {
        let rect = plane.visible_rect();
        let off = (rect.y() + (u64::from(out_y) * rect.height() as u64 / u64::from(target_h)) as usize) * plane.stride_samples() + rect.x();
        &plane.samples()[off..off + rect.width()]
    };
    fn alpha_weights['a](backend: SimdBackend, samples: PictureSamples<'a>, mask: &AtlasMultistreamSegment, pos: (u32, u32), len: usize, sub_x: bool, scratch: &'a mut Storage) -> Result<AtlasAlphaRow<'a>> => match samples {
        PictureSamples::Eight(pl) => Ok(AtlasAlphaRow::Eight(extract_alpha_row(backend, pl, mask, pos, len, sub_x, scratch)?)),
        PictureSamples::Ten(pl) => Ok(AtlasAlphaRow::Ten(extract_alpha_row(backend, pl, mask, pos, len, sub_x, scratch)?)),
    };
    fn extract_alpha_row['a, A: ResampleSample](backend: SimdBackend, plane: PlaneRef<'a, A>, mask: &AtlasMultistreamSegment, (ax, ay): (u32, u32), len: usize, sub_x: bool, scratch: &'a mut Storage) -> Result<&'a [A]> => {
        let src = row(plane, ay, mask.height);
        if src.len() == mask.width as usize && !sub_x { Ok(&src[ax as usize..ax as usize + len]) } else { let buf = A::storage_slice(scratch, len)?; A::nearest_atlas_row(backend, buf, src, mask.width, ax, sub_x)?; Ok(buf) }
    };
}
