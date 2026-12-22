// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Optional multistream presentation according to AV2 Annex D.

mod render;
mod resample;
mod sources;
pub use sources::{AtlasSampleInputs, AtlasSampleSource, AtlasSourceMap};
#[cfg(test)]
mod tests;

use std::fmt;
use std::hash::{Hash, Hasher};
use std::io;
use std::str::FromStr;

pub use pic_scale::ResamplingFunction;
use splot_core::headers::atlas_segment::{
    AtlasModeInfo, AtlasMultistreamInfo, AtlasMultistreamSegment,
};
use splot_core::headers::content_interpretation::{ColorPrimariesTriple, DerivedColorInfo};
use splot_core::simd::SimdBackend;
use splot_core::types::GLOBAL_XLAYER_ID;
use splot_recon::{PlaneRect, ReconError};

use self::render::FilteredWork;
use self::resample::{PlanCache, prepare_filtered};
use super::{ContentInterpretation, Picture, PictureSamples};
use crate::{
    AtlasLayout, BitDepth, DecodeLimitError, DecodeLimitName, DecodeLimitThreshold, DecodeLimits,
    PixelFormat, PlaneId, PlaneRef,
};
use AtlasCompositionError as E;

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b def_fns! { $($r)* } };
}
/// Error returned when parsing an [`AtlasResamplingFilter`] from a string fails.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "Unknown atlas resampling filter '{0}'. Use e.g. nearest, bilinear, lanczos3, spline36, or mitchell-netravalli."
)]
pub struct ParseAtlasResamplingFilterError(String);

/// Resampling policy for optional multistream atlas presentation (defaults to [`Self::NEAREST`]).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AtlasResamplingFilter(ResamplingFunction);

impl AtlasResamplingFilter {
    /// Native SIMD nearest-neighbor floor mapping.
    pub const NEAREST: Self = Self(ResamplingFunction::Nearest);
    /// Separable triangle filter with downscale antialiasing.
    pub const BILINEAR: Self = Self(ResamplingFunction::Bilinear);
    /// Separable windowed sinc filter with normalized radius 3.
    pub const LANCZOS3: Self = Self(ResamplingFunction::Lanczos3);
    /// Separable 6-tap piecewise cubic spline filter (`|x| < 3`).
    pub const SPLINE36: Self = Self(ResamplingFunction::Spline36);
    pub_getters! {
        "Wraps a [`ResamplingFunction`] for atlas presentation." #[must_use] const fn new(function: ResamplingFunction) -> Self => Self(function);
        "Returns the underlying [`ResamplingFunction`]." #[must_use] const fn function(self) -> ResamplingFunction => self.0;
        "Reports whether this filter uses Splot's native nearest-neighbor kernel." #[must_use] fn is_nearest(self) -> bool => self.0 == ResamplingFunction::Nearest;
    }
    def_fns! {
        /// Returns all resampling filters supported by `pic-scale`, starting with [`Self::NEAREST`].
        #[must_use] pub fn supported() -> Vec<Self> => {
            let mut filters = vec![Self::NEAREST];
            for id in 0..128u32 { let cand = Self(ResamplingFunction::from(id)); if !filters.contains(&cand) { filters.push(cand); } }
            filters
        };
    }
}
impl Default for AtlasResamplingFilter {
    def_fns! { fn default() -> Self => Self::NEAREST; }
}
impl Hash for AtlasResamplingFilter {
    def_fns! { fn hash[H: Hasher](&self, state: &mut H) => { std::mem::discriminant(&self.0).hash(state); }; }
}
impl From<ResamplingFunction> for AtlasResamplingFilter {
    def_fns! { fn from(function: ResamplingFunction) -> Self => Self(function); }
}
impl From<AtlasResamplingFilter> for ResamplingFunction {
    def_fns! { fn from(filter: AtlasResamplingFilter) -> Self => filter.0; }
}
def_fns! {
    fn normalized_key_eq(input: &str, candidate: &[u8]) -> bool => {
        let mut iter = input.bytes().filter(|&b| b != b'-' && b != b'_').peekable();
        iter.peek().is_some()
            && iter.clone().all(|b| b.is_ascii_alphanumeric())
            && iter.map(|b| b.to_ascii_lowercase()).eq(candidate.iter().filter(|&&b| b != b'-' && b != b'_').map(u8::to_ascii_lowercase))
    };
}
impl fmt::Display for AtlasResamplingFilter {
    def_fns! {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result => {
            let name = format!("{:?}", self.0);
            let bytes = name.as_bytes();
            for (idx, &byte) in bytes.iter().enumerate() {
                if byte.is_ascii_uppercase() && idx > 0 {
                    let prev = bytes[idx - 1];
                    if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && bytes.get(idx + 1).is_some_and(u8::is_ascii_lowercase)) {
                        f.write_str("-")?;
                    }
                }
                fmt::Write::write_char(f, char::from(byte.to_ascii_lowercase()))?;
            }
            Ok(())
        };
    }
}
impl FromStr for AtlasResamplingFilter {
    type Err = ParseAtlasResamplingFilterError;
    def_fns! {
        fn from_str(input: &str) -> std::result::Result<Self, Self::Err> => {
            if !input.is_empty() && input.is_ascii() {
                if normalized_key_eq(input, b"lanczos") { return Ok(Self::LANCZOS3); }
                for id in 0..128u32 {
                    let func = ResamplingFunction::from(id);
                    if normalized_key_eq(input, format!("{func:?}").as_bytes()) { return Ok(Self(func)); }
                }
            }
            Err(ParseAtlasResamplingFilterError(input.to_owned()))
        };
    }
}
pub_enums! {
    /// A presentation error leaves all decoded pictures available to the caller.
    #[derive(Debug, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum AtlasCompositionError {
        #[error("Select a multistream atlas with mode 3 or 4.")] UnsupportedMode,
        #[error("Use nearest-neighbor mapping. For alpha blends, query all inputs.")] UnsupportedSourceMap,
        #[error("The sample is outside the selected canvas plane.")] SampleOutOfBounds,
        #[error("The atlas has invalid geometry, stream identifiers, or alpha pairing.")] InvalidLayout,
        #[error("Supply a picture for extended layer {0}.")] MissingPicture(u8),
        #[error("Extended layer {0} is unexpected or occurs twice in this group.")] UnexpectedPicture(u8),
        #[error("Extended layer {0} has a different atlas association.")] StaleLayout(u8),
        #[error("Extended layer {0} has a different presentation timestamp.")] TimestampMismatch(u8),
        #[error("Use limited-range BT.709 textures with matching chroma format and bit depth.")] IncompatibleFormat,
        #[error(transparent)] Limit(DecodeLimitError),
        #[error("Cannot allocate the atlas compositor workspace.")] Allocation,
        #[error(transparent)] Plane(ReconError),
    }
}
macro_rules! impl_from_err {
    ($($src:ty => $var:ident;)+) => {$(
        impl From<$src> for AtlasCompositionError { fn from(err: $src) -> Self { Self::$var(err) } }
    )+};
}
impl_from_err! { DecodeLimitError => Limit; ReconError => Plane; }
type Result<T> = std::result::Result<T, AtlasCompositionError>;
pub_structs! {
    /// A reusable destination for explicit composition. It retains no input pictures.
    pub struct AtlasCompositor { limits: DecodeLimits, filter: AtlasResamplingFilter, ws: Workspace }
    #[derive(Default)]
    struct Workspace {
        canvas: Storage, alpha: Storage, plane_temp: Storage,
        alpha_plane: Storage, scale_scratch: Storage,
        plans: PlanCache,
    }
    #[derive(Default)]
    struct Storage { eight: Vec<u8>, ten: Vec<u16> }
    #[derive(Clone, Copy)]
    struct Geometry { size: [u32; 2], chroma: [u32; 2], depth: BitDepth, format: PixelFormat, samples: usize }
    #[derive(Clone, Copy)]
    struct PlaneExtent { sx: u8, sy: u8, vis_w: u32, vis_h: u32, full_w: u32, full_h: u32 }
    /// A borrowed composite in planar Y, U, V order. The next call can reuse its storage.
    pub struct AtlasComposite<'a> { geometry: Geometry, pts: i64, planes: [PictureSamples<'a>; 3] }
}
impl Workspace {
    def_fns! { fn clear_filtered(&mut self) => { self.plans.clear(); self.plane_temp.clear(); self.alpha_plane.clear(); self.scale_scratch.clear(); }; }
}
impl AtlasCompositor {
    pub_getters! {
        "Returns the active presentation resampling filter." #[must_use] const fn resampling_filter(&self) -> AtlasResamplingFilter => self.filter;
    }
    def_fns! {
        /// Creates an empty compositor using [`AtlasResamplingFilter::NEAREST`] (256 MiB default cap if unlimited).
        #[must_use] pub fn new(limits: DecodeLimits) -> Self => {
            let limits = match limits.max_decoded_frame_bytes() {
                DecodeLimitThreshold::Unlimited => limits.with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(256 * 1024 * 1024)),
                DecodeLimitThreshold::Max(_) => limits,
            };
            Self { limits, filter: AtlasResamplingFilter::NEAREST, ws: Workspace::default() }
        };
        /// Returns this compositor with its presentation resampling filter updated.
        #[must_use] pub fn with_resampling_filter(mut self, filter: impl Into<AtlasResamplingFilter>) -> Self => { self.set_resampling_filter(filter); self };
        /// Updates the presentation resampling filter and drops incompatible cached plans.
        pub fn set_resampling_filter(&mut self, filter: impl Into<AtlasResamplingFilter>) => {
            let filter = filter.into();
            if self.filter != filter { self.filter = filter; self.ws.clear_filtered(); }
        };
        /// Composes one group of pictures sharing `layout` and `pts` in limited-range BT.709 YCbCr.
        ///
        /// # Errors
        /// Returns immediately if an input is missing, stale, incompatible, or exceeds a limit.
        pub fn compose['a](&'a mut self, layout: &AtlasLayout, pts: i64, pictures: &[&Picture]) -> Result<AtlasComposite<'a>> => {
            let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) = &layout.atlas.mode_info else { return Err(E::UnsupportedMode); };
            let (streams, has_alpha) = validate_segments(&info.segments, self.limits)?;
            let mut frames = [None; 31];
            for &pic in pictures {
                let xl = pic.extended_layer_id().get();
                let slot = frames.get_mut(usize::from(xl)).ok_or(E::UnexpectedPicture(xl))?;
                if streams & (1 << xl) == 0 || slot.replace(pic).is_some() { return Err(E::UnexpectedPicture(xl)); }
                if pic.props().pts != pts { return Err(E::TimestampMismatch(xl)); }
            }
            let mut texture: Option<&Picture> = None;
            for (index, seg) in info.segments.iter().enumerate() {
                let id = seg.input_stream_id;
                let frame = frames[usize::from(id)].ok_or(E::MissingPicture(id))?;
                if !frame.atlas_associations().iter().any(|assoc| assoc.scope == GLOBAL_XLAYER_ID && assoc.layout.as_deref().is_some_and(|l| std::ptr::eq(l, layout) || l == layout) && assoc.segment_index() == Some(index)) {
                    return Err(E::StaleLayout(id));
                }
                if !seg.alpha_segment_flag {
                    let color = frame.content_interpretation().map_or(DerivedColorInfo::UNSPECIFIED, ContentInterpretation::derived_color);
                    if !compatible_color(color) || frame.pixel_format().is_monochrome() || texture.is_some_and(|o| (o.bit_depth(), o.pixel_format()) != (frame.bit_depth(), frame.pixel_format())) {
                        return Err(E::IncompatibleFormat);
                    }
                    texture = Some(frame);
                }
            }
            let texture = texture.ok_or(E::InvalidLayout)?;
            let (geometry, base_bytes) = Geometry::new_with_bytes([info.width, info.height], texture.pixel_format(), texture.bit_depth(), self.limits, has_alpha)?;
            let width = geometry.size[0] as usize;
            let needed = geometry.samples + usize::from(has_alpha) * width;
            let mask_bytes = usize::from(has_alpha) * 2 * width;
            if self.ws.alpha.capacity_bytes() > mask_bytes { self.ws.alpha.clear(); }
            if self.filter.is_nearest() {
                self.ws.clear_filtered();
                let used = (self.ws.canvas.capacity_bytes() as u64).saturating_add(mask_bytes as u64);
                if !self.limits.max_decoded_frame_bytes().allows(used) { self.ws.canvas.clear(); }
            } else {
                prepare_filtered(&mut self.ws, mask_bytes, self.filter, info, &frames, geometry, base_bytes, self.limits)?;
            }
            let mut work = (!self.filter.is_nearest()).then_some(FilteredWork {
                filter: self.filter, plans: &self.ws.plans, plane_temp: &mut self.ws.plane_temp,
                alpha_plane: &mut self.ws.alpha_plane, scale_scratch: &mut self.ws.scale_scratch,
            });
            let buf = match geometry.depth {
                BitDepth::Eight => render::CanvasBufMut::Eight(self.ws.canvas.eight_exclusive(needed)?),
                BitDepth::Ten => render::CanvasBufMut::Ten(self.ws.canvas.ten_exclusive(needed)?),
            };
            let planes = render::canvas(texture.backend, buf, &mut self.ws.alpha, info, &frames, geometry, work.as_mut())?;
            Ok(AtlasComposite { geometry, pts, planes })
        };
    }
}
def_fns! {
    fn validate_segments(segments: &[AtlasMultistreamSegment], limits: DecodeLimits) -> Result<(u32, bool)> => {
        let (mut streams, mut pending_alpha, mut has_alpha) = (0u32, false, false);
        for seg in segments {
            let id = seg.input_stream_id;
            if id >= GLOBAL_XLAYER_ID.get() || streams & (1 << id) != 0 || seg.width == 0 || seg.height == 0 || (pending_alpha && seg.alpha_segment_flag) { return Err(E::InvalidLayout); }
            streams |= 1 << id;
            limits.ensure(DecodeLimitName::MaxFrameWidth, u64::from(seg.width))?;
            limits.ensure(DecodeLimitName::MaxFrameHeight, u64::from(seg.height))?;
            pending_alpha = seg.alpha_segment_flag;
            has_alpha |= pending_alpha;
        }
        if pending_alpha || streams == 0 { return Err(E::InvalidLayout); }
        Ok((streams, has_alpha))
    };
    fn compatible_color(color: DerivedColorInfo) -> bool => {
        const BT709: ColorPrimariesTriple = ColorPrimariesTriple { color_primaries: 1, transfer_characteristics: 1, matrix_coefficients: 1 };
        !color.full_range && (color == DerivedColorInfo::UNSPECIFIED || color.code_points == BT709)
    };
}
impl Geometry {
    def_fns! {
        #[cfg(test)]
        fn new(size: [u32; 2], format: PixelFormat, depth: BitDepth, limits: DecodeLimits, has_alpha: bool) -> Result<Self> => Self::new_with_bytes(size, format, depth, limits, has_alpha).map(|(geo, _)| geo);
        fn new_with_bytes(size: [u32; 2], format: PixelFormat, depth: BitDepth, limits: DecodeLimits, has_alpha: bool) -> Result<(Self, u64)> => {
            let [width, height] = size;
            let chroma = [width >> format.subsampling_x(), height >> format.subsampling_y()];
            if chroma.contains(&0) { return Err(E::InvalidLayout); }
            limits.ensure(DecodeLimitName::MaxFrameWidth, u64::from(width))?;
            limits.ensure(DecodeLimitName::MaxFrameHeight, u64::from(height))?;
            let area = limits.ensure_mul(DecodeLimitName::MaxLumaSamplesPerFrame, u64::from(width), u64::from(height))?.actual();
            let samples = (u64::from(chroma[0]) * u64::from(chroma[1])).checked_mul(2).and_then(|val| val.checked_add(area)).ok_or(E::InvalidLayout)?;
            let bytes = if depth == BitDepth::Eight { 1 } else { 2 };
            let scratch = if has_alpha { u64::from(width) * (bytes + 2) } else { 0 };
            let total = samples.checked_mul(bytes).and_then(|val| val.checked_add(scratch)).ok_or(E::InvalidLayout)?;
            limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, total)?;
            Ok((Self { size, chroma, depth, format, samples: samples as usize }, total))
        };
        fn plane_size(self, plane: PlaneId) -> [u32; 2] => if plane == PlaneId::Y { self.size } else { self.chroma };
        fn plane_extent(self, seg: &AtlasMultistreamSegment, plane: PlaneId) -> PlaneExtent => {
            let (sx, sy) = if plane == PlaneId::Y { (0, 0) } else { (self.format.subsampling_x(), self.format.subsampling_y()) };
            PlaneExtent {
                sx, sy,
                vis_w: seg.width.min(self.size[0].saturating_sub(seg.top_left_pos_x)) >> sx,
                vis_h: seg.height.min(self.size[1].saturating_sub(seg.top_left_pos_y)) >> sy,
                full_w: seg.width >> sx, full_h: seg.height >> sy,
            }
        };
    }
}
impl PlaneExtent {
    def_fns! {
        const fn is_empty(self) -> bool => self.vis_w == 0 || self.vis_h == 0;
        const fn needs_temp(self, has_overlap: bool) -> bool => self.vis_w < self.full_w || self.vis_h < self.full_h || has_overlap;
    }
}
impl<'a> AtlasComposite<'a> {
    pub_getters! {
        "Width in luma samples." const fn width(&self) -> usize => self.geometry.size[0] as usize;
        "Height in luma samples." const fn height(&self) -> usize => self.geometry.size[1] as usize;
        "Native texture bit depth." const fn bit_depth(&self) -> BitDepth => self.geometry.depth;
        "Chroma sampling of the output." const fn pixel_format(&self) -> PixelFormat => self.geometry.format;
        "Presentation timestamp in the caller's time base." const fn pts(&self) -> i64 => self.pts;
        "Borrows one canvas plane." fn plane(&self, plane: PlaneId) -> Option<PictureSamples<'a>> => self.planes.get(plane.index()).copied();
    }
    def_fns! {
        /// Writes the Y, U, and V samples (10-bit as little-endian words) using `backend`.
        ///
        /// # Errors
        /// Returns the error from the writer.
        pub fn write_raw(&self, backend: SimdBackend, writer: &mut dyn io::Write) -> io::Result<()> => {
            for plane in self.planes {
                match plane {
                    PictureSamples::Eight(v) => splot_recon::write_visible_plane(backend, BitDepth::Eight, v, writer)?,
                    PictureSamples::Ten(v) => splot_recon::write_visible_plane(backend, BitDepth::Ten, v, writer)?,
                }
            }
            Ok(())
        };
    }
}
impl Storage {
    def_fns! {
        fn clear(&mut self) => { (self.eight, self.ten) = (Vec::new(), Vec::new()); };
        fn capacity_bytes(&self) -> usize => self.eight.capacity() + self.ten.capacity() * 2;
        fn shrink_to(&mut self, max_eight: usize, max_ten: usize) => {
            if self.eight.capacity() > max_eight { self.eight = Vec::new(); }
            if self.ten.capacity() > max_ten { self.ten = Vec::new(); }
        };
        fn eight_exclusive(&mut self, len: usize) -> Result<&mut [u8]> => { self.ten = Vec::new(); overwrite_buffer(&mut self.eight, len) };
        fn ten_exclusive(&mut self, len: usize) -> Result<&mut [u16]> => { self.eight = Vec::new(); overwrite_buffer(&mut self.ten, len) };
        fn eight(&mut self, len: usize) -> Result<&mut [u8]> => overwrite_buffer(&mut self.eight, len);
        fn ten(&mut self, len: usize) -> Result<&mut [u16]> => overwrite_buffer(&mut self.ten, len);
    }
}
def_fns! {
    fn overwrite_buffer[T: Default + Copy](storage: &mut Vec<T>, len: usize) -> Result<&mut [T]> => {
        if len > storage.capacity() { *storage = Vec::new(); storage.try_reserve_exact(len).map_err(|_| E::Allocation)?; }
        if len > storage.len() { storage.resize(len, T::default()); }
        Ok(&mut storage[..len])
    };
}
