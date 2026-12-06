// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Optional multistream presentation according to AV2 Annex D.

mod render;
mod resample;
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
use self::resample::{FilteredWorkspace, PlanCache, prepare_filtered};
use super::{ContentInterpretation, Picture, PictureSamples};
use crate::{
    AtlasLayout, BitDepth, DecodeLimitError, DecodeLimitName, DecodeLimitThreshold, DecodeLimits,
    PixelFormat, PlaneId, PlaneRef,
};

/// Error returned when parsing an [`AtlasResamplingFilter`] from a string fails.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "Unknown atlas resampling filter '{0}'. Use e.g. nearest, bilinear, lanczos3, spline36, or mitchell-netravalli."
)]
pub struct ParseAtlasResamplingFilterError(String);

/// Resampling policy for optional multistream atlas presentation.
///
/// Wraps [`ResamplingFunction`] so [`Self::default`] selects Splot's native [`Self::NEAREST`]
/// floor mapping while accepting every resampling algorithm supported by `pic-scale` through
/// [`From<ResamplingFunction>`] (for example, [`ResamplingFunction::Bilinear`],
/// [`ResamplingFunction::Lanczos3`], or [`ResamplingFunction::Spline36`]).
///
/// AV2 Annex D is informative and leaves resampling filter choice to the application.
/// [`ResamplingFunction::Nearest`] always runs through Splot's native SIMD
/// `floor(output * source_extent / segment_extent)` kernel without constructing a `pic-scale`
/// plan. Every other [`ResamplingFunction`] runs through `pic-scale`'s single-threaded Q15
/// planar resampler and implements Splot presentation policy rather than normative AV2 pixels.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AtlasResamplingFilter(ResamplingFunction);

impl AtlasResamplingFilter {
    /// Selects the visible source sample at `floor(output * source_extent / segment_extent)`.
    /// Same-size planes copy directly without constructing a filter plan.
    pub const NEAREST: Self = Self(ResamplingFunction::Nearest);
    /// Separable triangle filter with half-sample center alignment and downscale antialiasing.
    pub const BILINEAR: Self = Self(ResamplingFunction::Bilinear);
    /// Separable windowed sinc filter with normalized radius 3 (`sinc(x) * sinc(x / 3)`).
    pub const LANCZOS3: Self = Self(ResamplingFunction::Lanczos3);
    /// Separable 6-tap piecewise cubic spline filter (`|x| < 3`).
    pub const SPLINE36: Self = Self(ResamplingFunction::Spline36);

    /// Wraps a [`ResamplingFunction`] for atlas presentation.
    #[must_use]
    pub const fn new(function: ResamplingFunction) -> Self {
        Self(function)
    }

    /// Returns the underlying [`ResamplingFunction`].
    #[must_use]
    pub const fn function(self) -> ResamplingFunction {
        self.0
    }

    /// Reports whether this filter uses Splot's native nearest-neighbor kernel.
    #[must_use]
    pub fn is_nearest(self) -> bool {
        self.0 == ResamplingFunction::Nearest
    }

    /// Returns all resampling filters exposed by the underlying `pic-scale` backend,
    /// starting with [`Self::NEAREST`].
    #[must_use]
    pub fn supported() -> Vec<Self> {
        let mut filters = vec![Self::NEAREST];
        for id in 0..128u32 {
            let candidate = Self(ResamplingFunction::from(id));
            if !filters.contains(&candidate) {
                filters.push(candidate);
            }
        }
        filters
    }
}

impl Default for AtlasResamplingFilter {
    fn default() -> Self {
        Self::NEAREST
    }
}

impl Hash for AtlasResamplingFilter {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(&self.0).hash(state);
    }
}

impl From<ResamplingFunction> for AtlasResamplingFilter {
    fn from(function: ResamplingFunction) -> Self {
        Self(function)
    }
}

impl From<AtlasResamplingFilter> for ResamplingFunction {
    fn from(filter: AtlasResamplingFilter) -> Self {
        filter.0
    }
}

struct StackName {
    buf: [u8; 64],
    len: usize,
}

impl StackName {
    fn format_debug(function: ResamplingFunction) -> Option<Self> {
        use std::fmt::Write as _;
        let mut name = Self {
            buf: [0; 64],
            len: 0,
        };
        write!(name, "{function:?}").ok()?;
        Some(name)
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl fmt::Write for StackName {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let end = self.len.checked_add(bytes.len()).ok_or(fmt::Error)?;
        if end > self.buf.len() {
            return Err(fmt::Error);
        }
        self.buf[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

fn normalized_key_eq(input: &str, candidate: &[u8]) -> bool {
    let mut a = input.bytes().filter(|&b| b != b'-' && b != b'_');
    let mut b = candidate
        .iter()
        .copied()
        .filter(|&b| b != b'-' && b != b'_');
    let mut saw_any = false;
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) => {
                if !x.is_ascii_alphanumeric() || !x.eq_ignore_ascii_case(&y) {
                    return false;
                }
                saw_any = true;
            }
            (None, None) => return saw_any,
            _ => return false,
        }
    }
}

impl fmt::Display for AtlasResamplingFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(name) = StackName::format_debug(self.0) else {
            return write!(f, "{:?}", self.0);
        };
        let bytes = name.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b.is_ascii_uppercase() {
                if i > 0 {
                    let prev = bytes[i - 1];
                    let next_lower = bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase);
                    if prev.is_ascii_lowercase()
                        || prev.is_ascii_digit()
                        || (prev.is_ascii_uppercase() && next_lower)
                    {
                        f.write_str("-")?;
                    }
                }
                fmt::Write::write_char(f, char::from(b.to_ascii_lowercase()))?;
            } else {
                fmt::Write::write_char(f, char::from(b))?;
            }
        }
        Ok(())
    }
}

impl FromStr for AtlasResamplingFilter {
    type Err = ParseAtlasResamplingFilterError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        if input.is_empty() || !input.is_ascii() {
            return Err(ParseAtlasResamplingFilterError(input.to_owned()));
        }
        if normalized_key_eq(input, b"lanczos") {
            return Ok(Self::LANCZOS3);
        }
        for id in 0..128u32 {
            let func = ResamplingFunction::from(id);
            if let Some(name) = StackName::format_debug(func)
                && normalized_key_eq(input, name.as_bytes())
            {
                return Ok(Self(func));
            }
        }
        Err(ParseAtlasResamplingFilterError(input.to_owned()))
    }
}

/// A presentation error leaves all decoded pictures available to the caller.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AtlasCompositionError {
    /// The atlas uses a mode other than 3 or 4.
    #[error("Select a multistream atlas with mode 3 or 4.")]
    UnsupportedMode,
    /// The segment geometry or alpha pairing is invalid.
    #[error("The atlas has invalid geometry, stream identifiers, or alpha pairing.")]
    InvalidLayout,
    /// The group lacks a required extended layer.
    #[error("Supply a picture for extended layer {0}.")]
    MissingPicture(u8),
    /// The group includes an unused or repeated extended layer.
    #[error("Extended layer {0} is unexpected or occurs twice in this group.")]
    UnexpectedPicture(u8),
    /// The picture belongs to a different layout or segment.
    #[error("Extended layer {0} has a different atlas association.")]
    StaleLayout(u8),
    /// The caller assigned a different presentation timestamp to this picture.
    #[error("Extended layer {0} has a different presentation timestamp.")]
    TimestampMismatch(u8),
    /// The texture does not match the requested rendering format.
    #[error("Use limited-range BT.709 textures with matching chroma format and bit depth.")]
    IncompatibleFormat,
    /// The requested storage exceeds the resource policy.
    #[error(transparent)]
    Limit(#[from] DecodeLimitError),
    /// The allocator could not reserve storage for the compositor workspace.
    #[error("Cannot allocate the atlas compositor workspace.")]
    Allocation,
    /// The plane or sample storage is invalid.
    #[error(transparent)]
    Plane(#[from] ReconError),
}

type Result<T> = std::result::Result<T, AtlasCompositionError>;

/// A reusable destination for explicit composition. It retains no input pictures.
pub struct AtlasCompositor {
    limits: DecodeLimits,
    filter: AtlasResamplingFilter,
    canvas: Storage,
    alpha: Storage,
    plane_temp: Storage,
    alpha_plane: Storage,
    scale_scratch: Storage,
    plans: PlanCache,
}

#[derive(Default)]
struct Storage {
    eight: Vec<u8>,
    ten: Vec<u16>,
}

impl AtlasCompositor {
    /// Creates an empty compositor using [`AtlasResamplingFilter::NEAREST`].
    ///
    /// The byte limit covers the canvas, blend row scratch, temporary full-segment and alpha
    /// planes, resampling working scratch, and estimated coefficient-plan storage. An unlimited
    /// decode byte threshold selects a 256 MiB presentation budget. Splot-owned buffers use
    /// fallible allocation; upstream plan creation still relies on the standard allocator after
    /// Splot's preflight limit check.
    #[must_use]
    pub fn new(limits: DecodeLimits) -> Self {
        let limits = match limits.max_decoded_frame_bytes() {
            DecodeLimitThreshold::Unlimited => {
                limits.with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(256 * 1024 * 1024))
            }
            DecodeLimitThreshold::Max(_) => limits,
        };
        Self {
            limits,
            filter: AtlasResamplingFilter::NEAREST,
            canvas: Storage::default(),
            alpha: Storage::default(),
            plane_temp: Storage::default(),
            alpha_plane: Storage::default(),
            scale_scratch: Storage::default(),
            plans: PlanCache::default(),
        }
    }

    /// Returns this compositor with its presentation resampling filter updated.
    ///
    /// Accepts either [`AtlasResamplingFilter`] or any [`ResamplingFunction`] directly.
    /// Changing the filter drops incompatible cached plans and filtered temporaries.
    #[must_use]
    pub fn with_resampling_filter(mut self, filter: impl Into<AtlasResamplingFilter>) -> Self {
        self.set_resampling_filter(filter);
        self
    }

    /// Updates the presentation resampling filter and drops incompatible cached plans.
    pub fn set_resampling_filter(&mut self, filter: impl Into<AtlasResamplingFilter>) {
        let filter = filter.into();
        if self.filter != filter {
            self.filter = filter;
            self.plans.clear();
            self.plane_temp.clear();
            self.alpha_plane.clear();
            self.scale_scratch.clear();
        }
    }

    /// Returns the active presentation resampling filter.
    #[must_use]
    pub const fn resampling_filter(&self) -> AtlasResamplingFilter {
        self.filter
    }

    /// Composes one group of pictures that share a global layout and a presentation timestamp.
    /// Separate decoders must use a common time base and matching atlas contents, origin and source offset.
    ///
    /// This operation selects limited-range BT.709 YCbCr. It interprets unspecified color as BT.709.
    /// All textures must use the same bit depth and chroma format. Alpha can use either bit depth.
    ///
    /// Resampling policy:
    /// - [`AtlasResamplingFilter::NEAREST`] (and [`ResamplingFunction::Nearest`]) maps
    ///   `(output * source_extent) / segment_extent` (floor) via Splot's SIMD row kernel.
    /// - Every other [`ResamplingFunction`] maps half-sample centers
    ///   `(output + 0.5) * source_extent / segment_extent - 0.5` over the full declared segment
    ///   plane before canvas clipping, truncating taps outside the visible source rectangle and
    ///   renormalizing retained weights (widening support on downscales). It applies separable Q15
    ///   fixed-point coefficients (`(acc + 16384) >> 15`) in vertical-then-horizontal pass order
    ///   when both axes scale, saturating to `[0, (1 << bit_depth) - 1]` without limited-range
    ///   clamping. Same-size planes copy directly without building filter plans.
    /// - Chroma planes preserve Annex D floor-shifted dimensions and offsets. Alpha streams resample
    ///   independently to the alpha segment's luma dimensions at alpha's own bit depth, then reuse that
    ///   mask across luma and subsampled chroma with Annex D.5 blending and full-opacity (`alphaMax`)
    ///   outside the alpha rectangle.
    /// - Filtered resampling runs single-threaded with its backend's own CPU feature dispatch
    ///   (separate from Splot's `SimdBackend`), producing identical Q15 results across scalar, SSE4.1,
    ///   AVX2, and NEON paths.
    ///
    /// # Errors
    /// Returns immediately if an input is missing, stale, incompatible, or exceeds a limit.
    pub fn compose<'a>(
        &'a mut self,
        layout: &AtlasLayout,
        pts: i64,
        pictures: &[&Picture],
    ) -> Result<AtlasComposite<'a>> {
        let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) =
            &layout.atlas.mode_info
        else {
            return Err(AtlasCompositionError::UnsupportedMode);
        };
        let (streams, has_alpha) = validate_segments(&info.segments, self.limits)?;
        let mut frames = [None; 31];
        for &picture in pictures {
            let xlayer = picture.extended_layer_id().get();
            let slot = frames
                .get_mut(usize::from(xlayer))
                .ok_or(AtlasCompositionError::UnexpectedPicture(xlayer))?;
            if streams & (1 << xlayer) == 0 || slot.replace(picture).is_some() {
                return Err(AtlasCompositionError::UnexpectedPicture(xlayer));
            }
            if picture.props().pts != pts {
                return Err(AtlasCompositionError::TimestampMismatch(xlayer));
            }
        }
        let mut texture: Option<&Picture> = None;
        for (index, segment) in info.segments.iter().enumerate() {
            let id = segment.input_stream_id;
            let frame = frames[usize::from(id)].ok_or(AtlasCompositionError::MissingPicture(id))?;
            if !frame.atlas_associations().iter().any(|association| {
                association.scope == GLOBAL_XLAYER_ID
                    && association
                        .layout
                        .as_deref()
                        .is_some_and(|active| std::ptr::eq(active, layout) || active == layout)
                    && association.segment_index() == Some(index)
            }) {
                return Err(AtlasCompositionError::StaleLayout(id));
            }
            if !segment.alpha_segment_flag {
                let color = frame.content_interpretation().map_or(
                    DerivedColorInfo::UNSPECIFIED,
                    ContentInterpretation::derived_color,
                );
                if !compatible_color(color)
                    || frame.pixel_format().is_monochrome()
                    || texture.is_some_and(|other| {
                        (other.bit_depth(), other.pixel_format())
                            != (frame.bit_depth(), frame.pixel_format())
                    })
                {
                    return Err(AtlasCompositionError::IncompatibleFormat);
                }
                texture = Some(frame);
            }
        }
        let texture = texture.ok_or(AtlasCompositionError::InvalidLayout)?;
        let (geometry, base_bytes) = Geometry::new_with_bytes(
            [info.width, info.height],
            texture.pixel_format(),
            texture.bit_depth(),
            self.limits,
            has_alpha,
        )?;
        let backend = texture.backend;
        let width = geometry.size[0] as usize;
        let needed = geometry.samples + if has_alpha { width } else { 0 };
        let mask_bytes = if has_alpha { 2 * width } else { 0 };
        if self.alpha.capacity_bytes() > mask_bytes {
            self.alpha.clear();
        }
        if self.filter.is_nearest() {
            self.plans.clear();
            self.plane_temp.clear();
            self.alpha_plane.clear();
            self.scale_scratch.clear();
            if !self
                .limits
                .max_decoded_frame_bytes()
                .allows((self.canvas.capacity_bytes() as u64).saturating_add(mask_bytes as u64))
            {
                self.canvas.clear();
            }
        } else {
            let mut workspace = FilteredWorkspace {
                canvas: &mut self.canvas,
                plane_temp: &mut self.plane_temp,
                alpha_plane: &mut self.alpha_plane,
                scale_scratch: &mut self.scale_scratch,
                mask_bytes,
            };
            prepare_filtered(
                &mut self.plans,
                &mut workspace,
                self.filter,
                info,
                &frames,
                geometry,
                base_bytes,
                self.limits,
            )?;
        }
        let storage = &mut self.canvas;
        let mut filtered_work = (!self.filter.is_nearest()).then_some(FilteredWork {
            filter: self.filter,
            plans: &self.plans,
            plane_temp: &mut self.plane_temp,
            alpha_plane: &mut self.alpha_plane,
            scale_scratch: &mut self.scale_scratch,
        });
        let planes = match geometry.depth {
            BitDepth::Eight => render::canvas(
                backend,
                storage.eight_exclusive(needed)?,
                &mut self.alpha,
                info,
                &frames,
                geometry,
                filtered_work.as_mut(),
            )?,
            BitDepth::Ten => render::canvas(
                backend,
                storage.ten_exclusive(needed)?,
                &mut self.alpha,
                info,
                &frames,
                geometry,
                filtered_work.as_mut(),
            )?,
        };
        Ok(AtlasComposite {
            geometry,
            pts,
            planes,
        })
    }
}

fn validate_segments(
    segments: &[AtlasMultistreamSegment],
    limits: DecodeLimits,
) -> Result<(u32, bool)> {
    let mut streams = 0u32;
    let mut pending_alpha = false;
    let mut has_alpha = false;
    for segment in segments {
        let id = segment.input_stream_id;
        if id >= GLOBAL_XLAYER_ID.get()
            || streams & (1 << id) != 0
            || segment.width == 0
            || segment.height == 0
            || (pending_alpha && segment.alpha_segment_flag)
        {
            return Err(AtlasCompositionError::InvalidLayout);
        }
        streams |= 1 << id;
        limits.ensure(DecodeLimitName::MaxFrameWidth, u64::from(segment.width))?;
        limits.ensure(DecodeLimitName::MaxFrameHeight, u64::from(segment.height))?;
        pending_alpha = segment.alpha_segment_flag;
        has_alpha |= pending_alpha;
    }
    if pending_alpha || streams == 0 {
        return Err(AtlasCompositionError::InvalidLayout);
    }
    Ok((streams, has_alpha))
}

fn compatible_color(color: DerivedColorInfo) -> bool {
    let bt709 = ColorPrimariesTriple {
        color_primaries: 1,
        transfer_characteristics: 1,
        matrix_coefficients: 1,
    };
    !color.full_range && (color == DerivedColorInfo::UNSPECIFIED || color.code_points == bt709)
}

#[derive(Clone, Copy)]
struct Geometry {
    size: [u32; 2],
    chroma: [u32; 2],
    depth: BitDepth,
    format: PixelFormat,
    samples: usize,
}

impl Geometry {
    #[cfg(test)]
    pub fn new(
        size: [u32; 2],
        format: PixelFormat,
        depth: BitDepth,
        limits: DecodeLimits,
        has_alpha: bool,
    ) -> Result<Self> {
        Self::new_with_bytes(size, format, depth, limits, has_alpha).map(|(g, _)| g)
    }

    fn new_with_bytes(
        size: [u32; 2],
        format: PixelFormat,
        depth: BitDepth,
        limits: DecodeLimits,
        has_alpha: bool,
    ) -> Result<(Self, u64)> {
        let [width, height] = size;
        let chroma = [
            width >> format.subsampling_x(),
            height >> format.subsampling_y(),
        ];
        if chroma.contains(&0) {
            return Err(AtlasCompositionError::InvalidLayout);
        }
        limits.ensure(DecodeLimitName::MaxFrameWidth, u64::from(width))?;
        limits.ensure(DecodeLimitName::MaxFrameHeight, u64::from(height))?;
        let area = limits
            .ensure_mul(
                DecodeLimitName::MaxLumaSamplesPerFrame,
                u64::from(width),
                u64::from(height),
            )?
            .actual();
        let uv = u64::from(chroma[0]) * u64::from(chroma[1]);
        let samples = uv
            .checked_mul(2)
            .and_then(|x| x.checked_add(area))
            .ok_or(AtlasCompositionError::InvalidLayout)?;
        let bytes = if depth == BitDepth::Eight { 1 } else { 2 };
        let scratch = if has_alpha {
            u64::from(width) * (bytes + 2)
        } else {
            0
        };
        let total = samples
            .checked_mul(bytes)
            .and_then(|x| x.checked_add(scratch))
            .ok_or(AtlasCompositionError::InvalidLayout)?;
        limits.ensure_allocation_len(DecodeLimitName::MaxDecodedFrameBytes, total)?;
        Ok((
            Self {
                size,
                chroma,
                depth,
                format,
                samples: samples as usize,
            },
            total,
        ))
    }

    fn plane_size(self, plane: PlaneId) -> [u32; 2] {
        if plane == PlaneId::Y {
            self.size
        } else {
            self.chroma
        }
    }

    fn plane_extent(self, segment: &AtlasMultistreamSegment, plane: PlaneId) -> PlaneExtent {
        let sx = if plane == PlaneId::Y {
            0
        } else {
            self.format.subsampling_x()
        };
        let sy = if plane == PlaneId::Y {
            0
        } else {
            self.format.subsampling_y()
        };
        let vis_w = segment
            .width
            .min(self.size[0].saturating_sub(segment.top_left_pos_x))
            >> sx;
        let vis_h = segment
            .height
            .min(self.size[1].saturating_sub(segment.top_left_pos_y))
            >> sy;
        PlaneExtent {
            sx,
            sy,
            vis_w,
            vis_h,
            full_w: segment.width >> sx,
            full_h: segment.height >> sy,
        }
    }
}

#[derive(Clone, Copy)]
struct PlaneExtent {
    sx: u8,
    sy: u8,
    vis_w: u32,
    vis_h: u32,
    full_w: u32,
    full_h: u32,
}

impl PlaneExtent {
    const fn is_empty(self) -> bool {
        self.vis_w == 0 || self.vis_h == 0
    }

    const fn needs_temp(self, has_overlap: bool) -> bool {
        self.vis_w < self.full_w || self.vis_h < self.full_h || has_overlap
    }
}

/// A borrowed composite in planar Y, U, V order. The next call can reuse its storage.
pub struct AtlasComposite<'a> {
    geometry: Geometry,
    pts: i64,
    planes: [PictureSamples<'a>; 3],
}

impl<'a> AtlasComposite<'a> {
    /// Width in luma samples.
    pub const fn width(&self) -> usize {
        self.geometry.size[0] as usize
    }
    /// Height in luma samples.
    pub const fn height(&self) -> usize {
        self.geometry.size[1] as usize
    }
    /// Native texture bit depth.
    pub const fn bit_depth(&self) -> BitDepth {
        self.geometry.depth
    }
    /// Chroma sampling of the output.
    pub const fn pixel_format(&self) -> PixelFormat {
        self.geometry.format
    }
    /// Presentation timestamp in the caller's time base.
    pub const fn pts(&self) -> i64 {
        self.pts
    }
    /// Borrows one canvas plane.
    pub fn plane(&self, plane: PlaneId) -> Option<PictureSamples<'a>> {
        self.planes.get(plane.index()).copied()
    }
    /// Writes the Y, U, and V samples. Ten-bit samples use little-endian words.
    ///
    /// # Errors
    /// Returns the error from the writer.
    pub fn write_raw(&self, writer: &mut dyn io::Write) -> io::Result<()> {
        for plane in self.planes {
            match plane {
                PictureSamples::Eight(view) => {
                    splot_recon::write_visible_plane(BitDepth::Eight, view, writer)?;
                }
                PictureSamples::Ten(view) => {
                    splot_recon::write_visible_plane(BitDepth::Ten, view, writer)?;
                }
            }
        }
        Ok(())
    }
}

impl Storage {
    fn clear(&mut self) {
        self.eight = Vec::new();
        self.ten = Vec::new();
    }

    fn capacity_bytes(&self) -> usize {
        self.eight.capacity() + self.ten.capacity() * 2
    }

    fn shrink_to(&mut self, max_eight: usize, max_ten: usize) {
        if self.eight.capacity() > max_eight {
            self.eight = Vec::new();
        }
        if self.ten.capacity() > max_ten {
            self.ten = Vec::new();
        }
    }

    fn eight_exclusive(&mut self, len: usize) -> Result<&mut [u8]> {
        self.ten = Vec::new();
        overwrite_buffer(&mut self.eight, len)
    }

    fn ten_exclusive(&mut self, len: usize) -> Result<&mut [u16]> {
        self.eight = Vec::new();
        overwrite_buffer(&mut self.ten, len)
    }

    fn eight(&mut self, len: usize) -> Result<&mut [u8]> {
        overwrite_buffer(&mut self.eight, len)
    }

    fn ten(&mut self, len: usize) -> Result<&mut [u16]> {
        overwrite_buffer(&mut self.ten, len)
    }
}

fn overwrite_buffer<T: Default + Copy>(storage: &mut Vec<T>, len: usize) -> Result<&mut [T]> {
    if len > storage.capacity() {
        *storage = Vec::new();
        storage
            .try_reserve_exact(len)
            .map_err(|_| AtlasCompositionError::Allocation)?;
    }
    if len > storage.len() {
        storage.resize(len, T::default());
    }
    Ok(&mut storage[..len])
}
