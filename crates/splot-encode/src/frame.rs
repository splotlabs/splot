// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned source frames: three tightly packed planes, `u8` for 8-bit samples and
//! `u16` for 10-bit samples; the chroma planes of a monochrome frame are empty.

use std::sync::Arc;

use core::any::Any;

use fearless_simd::{Simd, SimdBase as _, SimdMask as _, u16x16};
use splot_recon::{BitDepth, DecodedFrame, PlaneId, PlaneSize, PlaneSlice, ReconSample};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::xpsnr::Activity;

/// The Y, U and V planes of a [`SourceFrame`] as `(samples, stride)`, in the
/// sample type of its bit depth; U and V are empty for monochrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourcePlanes<'a> {
    /// The planes of an 8-bit frame.
    Eight([(&'a [u8], usize); 3]),
    /// The planes of a 10-bit frame.
    Ten([(&'a [u16], usize); 3]),
}

/// The owner of samples in the type of the video: `u8` for 8 bits, `u16` for
/// 10 bits. All frames of one encoder have one bit depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByDepth<E, T> {
    Eight(E),
    Ten(T),
}

/// Evaluates one expression on what a [`ByDepth`] holds. After `map`, the
/// result is a [`ByDepth`] of the two values.
macro_rules! by_depth {
    (map $owner:expr, $name:pat => $value:expr) => {
        match $owner {
            $crate::frame::ByDepth::Eight($name) => $crate::frame::ByDepth::Eight($value),
            $crate::frame::ByDepth::Ten($name) => $crate::frame::ByDepth::Ten($value),
        }
    };
    ($owner:expr, $name:pat => $value:expr) => {
        match $owner {
            $crate::frame::ByDepth::Eight($name) => $value,
            $crate::frame::ByDepth::Ten($name) => $value,
        }
    };
}
pub(crate) use by_depth;

/// Gives a [`ByDepth`] the methods of the values it holds: each one in the
/// list of signatures calls the method of the same name on the held value.
macro_rules! depth_methods {
    () => {};
    ($vis:vis fn $name:ident(&self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?; $($rest:tt)*) => {
        #[inline]
        $vis fn $name(&self $(, $arg: $ty)*) $(-> $ret)? {
            $crate::frame::by_depth!(self, held => held.$name($($arg),*))
        }
        $crate::frame::depth_methods! { $($rest)* }
    };
    ($vis:vis fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?; $($rest:tt)*) => {
        #[inline]
        $vis fn $name(&mut self $(, $arg: $ty)*) $(-> $ret)? {
            $crate::frame::by_depth!(self, held => held.$name($($arg),*))
        }
        $crate::frame::depth_methods! { $($rest)* }
    };
}
pub(crate) use depth_methods;

impl<E, T> ByDepth<E, T> {
    pub(crate) const fn as_ref(&self) -> ByDepth<&E, &T> {
        by_depth!(map self, held => held)
    }

    pub(crate) const fn as_mut(&mut self) -> ByDepth<&mut E, &mut T> {
        by_depth!(map self, held => held)
    }

    /// The value of 8-bit video.
    pub(crate) fn eight(self) -> Option<E> {
        match self {
            Self::Eight(held) => Some(held),
            Self::Ten(_) => None,
        }
    }

    /// The value of 10-bit video.
    pub(crate) fn ten(self) -> Option<T> {
        match self {
            Self::Eight(_) => None,
            Self::Ten(held) => Some(held),
        }
    }

    /// Both values, or the error that their sample types differ.
    pub(crate) fn zip<E2, T2>(self, other: ByDepth<E2, T2>) -> Pair<E, E2, T, T2> {
        match (self, other) {
            (Self::Eight(a), ByDepth::Eight(b)) => Ok(ByDepth::Eight((a, b))),
            (Self::Ten(a), ByDepth::Ten(b)) => Ok(ByDepth::Ten((a, b))),
            _ => Err(MixedDepths),
        }
    }
}

/// The result of [`ByDepth::zip`].
type Pair<E, E2, T, T2> = core::result::Result<ByDepth<(E, E2), (T, T2)>, MixedDepths>;

/// Two parts of one encoder hold samples of different types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("samples of different types")]
pub(crate) struct MixedDepths;

/// The sample type of the source, the reconstruction and the references of
/// video of `bit_depth`.
pub(crate) const fn sample_type(bit_depth: BitDepth) -> ByDepth<(), ()> {
    match bit_depth {
        BitDepth::Eight => ByDepth::Eight(()),
        BitDepth::Ten => ByDepth::Ten(()),
    }
}

/// The [`SourceFrame::views`] in the sample type of the video.
pub(crate) type SourceViews<'a> =
    ByDepth<[Option<PlaneSlice<'a, u8>>; 3], [Option<PlaneSlice<'a, u16>>; 3]>;

/// The owned samples of [`SourcePlanes`], each plane packed.
pub(crate) type PlaneStorage = ByDepth<[Vec<u8>; 3], [Vec<u16>; 3]>;

/// One input frame. Its plane sizes and bit depth come from the [`Config`] it was
/// built for, and every sample is in range for that bit depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFrame {
    pts: u64,
    key_frame: bool,
    bit_depth: BitDepth,
    sizes: [PlaneSize; 3],
    plane_count: u8,
    planes: PlaneStorage,
    /// Set when the encoder takes the frame.
    pub(crate) activity: Option<Arc<Activity>>,
}

fn pack_plane_sizes(sizes: &[PlaneSize]) -> ([PlaneSize; 3], u8) {
    let luma = sizes[0];
    let packed = match sizes {
        [y, u, v] => [*y, *u, *v],
        _ => [luma, luma, luma],
    };
    (packed, sizes.len() as u8)
}

impl SourceFrame {
    /// Takes ownership of tightly packed Y, U and V planes; U and V are empty
    /// for monochrome.
    ///
    /// # Errors
    /// Returns [`Error::PlaneSizeMismatch`] when a plane does not hold exactly
    /// its width times height samples, [`Error::SampleOutOfRange`] when a sample
    /// exceeds the bit depth, or a configuration error from
    /// [`Config::plane_sizes`].
    pub fn new(config: &Config, pts: u64, planes: [Vec<u16>; 3]) -> Result<Self> {
        Self::new_with_backend(Self::input_backend(), config, pts, planes)
    }

    pub(crate) fn input_backend() -> Option<splot_core::simd::SimdBackend> {
        if crate::kernels::STATIC_BASELINE {
            None
        } else {
            crate::simd_backend()
        }
    }

    pub(crate) fn new_with_backend(
        backend: Option<splot_core::simd::SimdBackend>,
        config: &Config,
        pts: u64,
        planes: [Vec<u16>; 3],
    ) -> Result<Self> {
        let (sizes, plane_count) = config.with_plane_sizes(pack_plane_sizes)?;
        let active = &sizes[..usize::from(plane_count)];
        let max = config.bit_depth.max_sample();
        let mut narrow = [const { Vec::new() }; 3];
        crate::kernels::encode_simd!(backend, simd => {
            for (plane, samples) in planes.iter().enumerate() {
                let expected = active
                    .get(plane)
                    .map_or(0, |size| size.width() * size.height());
                if samples.len() != expected {
                    return Err(Error::PlaneSizeMismatch {
                        plane,
                        expected,
                        actual: samples.len(),
                    });
                }
                let bytes = (config.bit_depth == BitDepth::Eight).then(|| &mut narrow[plane]);
                check_samples(simd, samples, plane, max, bytes)?;
            }
            Ok::<_, Error>(())
        })?;
        Ok(Self {
            pts,
            key_frame: false,
            bit_depth: config.bit_depth,
            sizes,
            plane_count,
            planes: match sample_type(config.bit_depth) {
                ByDepth::Eight(()) => PlaneStorage::Eight(narrow),
                ByDepth::Ten(()) => PlaneStorage::Ten(planes),
            },
            activity: None,
        })
    }

    /// Copies strided 8-bit planes given as `(samples, stride)`; needs an 8-bit
    /// `config`. Monochrome ignores the U and V planes.
    ///
    /// # Errors
    /// Returns [`Error::BitDepthMismatch`] for a non-8-bit `config`,
    /// [`Error::InvalidStride`] or [`Error::PlaneSizeMismatch`] for a bad
    /// stride or a short plane, or a configuration error from [`Config::plane_sizes`].
    pub fn from_u8(config: &Config, pts: u64, planes: [(&[u8], usize); 3]) -> Result<Self> {
        if config.bit_depth != BitDepth::Eight {
            return Err(Error::BitDepthMismatch {
                expected: config.bit_depth,
                actual: BitDepth::Eight,
            });
        }
        Self::from_strided(config, pts, planes, |sizes| {
            let bytes = pack(planes, sizes, |_, row, dst| {
                dst.extend_from_slice(row);
                Ok(())
            })?;
            Ok(PlaneStorage::Eight(bytes))
        })
    }

    /// Copies strided 16-bit planes given as `(samples, stride)`. Monochrome
    /// ignores the U and V planes.
    ///
    /// # Errors
    /// Returns [`Error::InvalidStride`] or [`Error::PlaneSizeMismatch`] for a
    /// bad stride or a short plane, [`Error::SampleOutOfRange`] for a visible
    /// sample above the bit depth, or a configuration error from [`Config::plane_sizes`].
    pub fn from_u16(config: &Config, pts: u64, planes: [(&[u16], usize); 3]) -> Result<Self> {
        Self::from_strided(config, pts, planes, |sizes| {
            let max = config.bit_depth.max_sample();
            crate::kernels::encode_simd!(simd => match sample_type(config.bit_depth) {
                ByDepth::Eight(()) => pack(planes, sizes, |p, row, dst| {
                    check_samples(simd, row, p, max, Some(dst))
                }).map(PlaneStorage::Eight),
                ByDepth::Ten(()) => pack(planes, sizes, |p, row, dst| {
                    check_samples(simd, row, p, max, None)?;
                    dst.extend_from_slice(row);
                    Ok(())
                }).map(PlaneStorage::Ten),
            })
        })
    }

    fn from_strided<T: ReconSample>(
        config: &Config,
        pts: u64,
        planes: [(&[T], usize); 3],
        collect: impl FnOnce(&[PlaneSize]) -> Result<PlaneStorage>,
    ) -> Result<Self> {
        let (sizes, plane_count) = config.with_plane_sizes(pack_plane_sizes)?;
        let active = &sizes[..usize::from(plane_count)];
        for (plane, (&(samples, stride), size)) in planes.iter().zip(active).enumerate() {
            let (width, height) = (size.width(), size.height());
            if stride < width {
                return Err(Error::InvalidStride {
                    plane,
                    stride,
                    width,
                });
            }
            let needed = stride.saturating_mul(height - 1).saturating_add(width);
            if samples.len() < needed {
                return Err(Error::PlaneSizeMismatch {
                    plane,
                    expected: needed,
                    actual: samples.len(),
                });
            }
        }
        Ok(Self {
            pts,
            key_frame: false,
            bit_depth: config.bit_depth,
            sizes,
            plane_count,
            planes: collect(active)?,
            activity: None,
        })
    }

    /// Presentation timestamp in a unit of the caller. The encoder only copies
    /// it to [`crate::Packet::pts`] and [`crate::FrameStats::pts`]: it can
    /// repeat or decrease, and rate control uses [`Config::frame_rate`].
    #[must_use]
    pub fn pts(&self) -> u64 {
        self.pts
    }

    /// Requests a closed-loop key frame for this frame.
    ///
    /// The encoder codes the frames sent before it first, in a shorter
    /// mini-GOP if necessary, and the next periodic key frame is
    /// [`Config::keyint`] frames after it. The request does not change the
    /// delay, and rate control treats the frame as any key frame. The packet
    /// with the display index of this frame has
    /// [`crate::Packet::random_access`] set.
    #[must_use]
    pub fn with_key_frame(mut self) -> Self {
        self.key_frame = true;
        self
    }

    pub(crate) fn wants_key_frame(&self) -> bool {
        self.key_frame
    }

    pub(crate) fn mostly_repeated_rows(&self) -> bool {
        by_depth!(&self.planes, [y, ..] => {
            let rows = y.chunks_exact(self.sizes[0].width());
            let half = rows.len() / 2;
            rows.clone().zip(rows.skip(1)).filter(|(a, b)| a == b).nth(half).is_some()
        })
    }

    /// Sample bit depth.
    #[must_use]
    pub fn bit_depth(&self) -> BitDepth {
        self.bit_depth
    }

    /// Sizes of the Y, U and V planes; Y alone for monochrome.
    #[must_use]
    pub fn plane_sizes(&self) -> &[PlaneSize] {
        &self.sizes[..usize::from(self.plane_count)]
    }

    /// The Y, U and V planes, each packed with stride equal to its width.
    #[must_use]
    pub fn planes(&self) -> SourcePlanes<'_> {
        match &self.planes {
            PlaneStorage::Eight(planes) => SourcePlanes::Eight(self.strided(planes)),
            PlaneStorage::Ten(planes) => SourcePlanes::Ten(self.strided(planes)),
        }
    }

    /// [`SourceFrame::planes`] for a stage that reads this frame together with
    /// a frame of samples `T`. All frames of one encoder have one bit depth.
    pub(crate) fn planes_of<T: ReconSample>(&self) -> Option<[(&[T], usize); 3]> {
        let planes: &dyn Any = match &self.planes {
            PlaneStorage::Eight(planes) => planes,
            PlaneStorage::Ten(planes) => planes,
        };
        let planes = planes.downcast_ref();
        debug_assert!(planes.is_some(), "frames of two bit depths");
        planes.map(|planes| self.strided(planes))
    }

    fn strided<'a, T>(&self, planes: &'a [Vec<T>; 3]) -> [(&'a [T], usize); 3] {
        core::array::from_fn(|p| {
            let stride = self.plane_sizes().get(p).map_or(0, |size| size.width());
            (planes[p].as_slice(), stride)
        })
    }

    /// The view of each plane the frame has, from its [`SourceFrame::planes`].
    pub(crate) fn views<'a, T: ReconSample>(
        &self,
        planes: [(&'a [T], usize); 3],
    ) -> [Option<PlaneSlice<'a, T>>; 3] {
        core::array::from_fn(|p| {
            let size = self.plane_sizes().get(p)?;
            PlaneSlice::from_contiguous(planes[p].0, size.width(), size.height()).ok()
        })
    }

    /// The view of each plane the frame has.
    pub(crate) fn depth_views(&self) -> SourceViews<'_> {
        by_depth!(map &self.planes, planes => self.views(self.strided(planes)))
    }

    /// The frame with `planes`, which have the sizes `sizes` and the bit depth
    /// and sample range of this frame. It keeps the activity of a frame of the
    /// same size.
    pub(crate) fn with_planes(&self, sizes: &[PlaneSize], planes: PlaneStorage) -> Self {
        let same_size = sizes == self.plane_sizes();
        let (sizes, plane_count) = pack_plane_sizes(sizes);
        Self {
            pts: self.pts,
            key_frame: self.key_frame,
            bit_depth: self.bit_depth,
            sizes,
            plane_count,
            planes,
            activity: self.activity.clone().filter(|_| same_size),
        }
    }
}

/// The visible rows of a strided plane.
fn rows<T>((samples, stride): (&[T], usize), size: PlaneSize) -> impl Iterator<Item = &[T]> {
    let rows = samples.chunks(stride).take(size.height());
    rows.map(move |row| &row[..size.width()])
}

/// The visible samples of `planes`, converted and packed.
fn pack<T, O>(
    planes: [(&[T], usize); 3],
    sizes: &[PlaneSize],
    append: impl Fn(usize, &[T], &mut Vec<O>) -> Result<()>,
) -> Result<[Vec<O>; 3]> {
    let mut packed = [const { Vec::new() }; 3];
    for (p, &size) in sizes.iter().enumerate() {
        let dst = &mut packed[p];
        dst.reserve_exact(size.width() * size.height());
        for row in rows(planes[p], size) {
            append(p, row, dst)?;
        }
    }
    Ok(packed)
}

#[inline]
fn check_samples<S: Simd>(
    simd: S,
    samples: &[u16],
    plane: usize,
    max: u16,
    mut narrow: Option<&mut Vec<u8>>,
) -> Result<()> {
    if let Some(dst) = &mut narrow {
        dst.reserve(samples.len());
    }
    splot_core::in_scope!(simd, {
        let mut check = {
            #[inline(always)]
            |values: u16x16<S>, len| {
                let mask = values.simd_gt(u16x16::splat(simd, max)).to_bitmask();
                if mask != 0 {
                    let sample = values.as_array()[mask.trailing_zeros() as usize];
                    return Err(Error::SampleOutOfRange { plane, sample, max });
                }
                if let Some(dst) = &mut narrow {
                    let mut group = [0u8; 16];
                    crate::kernels::motion::store16(values, &mut group);
                    dst.extend_from_slice(&group[16 - len..]);
                }
                Ok(())
            }
        };
        let (groups, rest) = samples.as_chunks();
        for group in groups {
            check(u16x16::load_array_ref(simd, group), 16usize)?;
        }
        if !rest.is_empty() {
            check(crate::kernels::load_last16(simd, samples), rest.len())?;
        }
        Ok(())
    })
}

/// The visible samples of each plane, packed like [`SourceFrame`] planes.
pub(crate) fn visible_planes<T: ReconSample>(frame: &DecodedFrame<T>) -> [Vec<T>; 3] {
    [PlaneId::Y, PlaneId::U, PlaneId::V].map(|id| {
        let Some(plane) = frame.plane(id) else {
            return Vec::new();
        };
        let size = plane.visible_size();
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for row in plane.visible_rows() {
            samples.extend_from_slice(row);
        }
        samples
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strided_u8_input_is_packed() -> Result<()> {
        let config = Config::new(3, 2);
        let y = [1, 2, 3, 9, 4, 5, 6];
        let frame = SourceFrame::from_u8(&config, 7, [(&y, 4), (&[8, 8], 2), (&[9, 9], 2)])?;
        let packed = [(&[1, 2, 3, 4, 5, 6][..], 3), (&[8, 8], 2), (&[9, 9], 2)];
        assert_eq!(frame.planes(), SourcePlanes::Eight(packed));
        assert_eq!(frame.pts(), 7);
        Ok(())
    }

    /// Every constructor gives the same 8-bit frame for the same samples; the
    /// padding of `u16` rows is above the bit depth.
    #[test]
    fn constructors_agree_on_eight_bit_samples() -> Result<()> {
        use splot_recon::PixelFormat::{Monochrome, Yuv420, Yuv422, Yuv444};
        for (chroma, (width, height), pad) in [
            (Monochrome, (5, 3), 2),
            (Yuv420, (1, 1), 0),
            (Yuv420, (35, 17), 5),
            (Yuv422, (34, 3), 1),
            (Yuv444, (7, 5), 9),
        ] {
            let mut config = Config::new(width, height);
            config.chroma = chroma;
            let sizes = config.plane_sizes()?;
            let widths = core::array::from_fn::<_, 3, _>(|p| sizes.get(p).map_or(0, |s| s.width()));
            let packed: [Vec<u8>; 3] = core::array::from_fn(|p| {
                let len = sizes.get(p).map_or(0, |s| s.width() * s.height());
                (0..len).map(|i| (i * 37 + p * 91) as u8).collect()
            });
            let strided = |p: usize| -> Vec<u16> {
                let rows = packed[p].chunks(widths[p].max(1));
                rows.flat_map(|row| row.iter().map(|&v| v.into()).chain(vec![u16::MAX; pad]))
                    .collect()
            };
            let wide = [0, 1, 2].map(strided);
            let narrow = wide
                .each_ref()
                .map(|plane| plane.iter().map(|&v| v as u8).collect());
            let narrow: [Vec<u8>; 3] = narrow;
            let frame = SourceFrame::from_u8(
                &config,
                3,
                core::array::from_fn(|p| (&narrow[p][..], widths[p] + pad)),
            )?;
            let views = core::array::from_fn(|p| (&packed[p][..], widths[p]));
            assert_eq!(frame.planes(), SourcePlanes::Eight(views), "{chroma:?}");
            let from_u16 = SourceFrame::from_u16(
                &config,
                3,
                core::array::from_fn(|p| (&wide[p][..], widths[p] + pad)),
            )?;
            assert_eq!(from_u16, frame, "{chroma:?}");
            assert_eq!(SourceFrame::new(&config, 3, frame.samples())?, frame);
        }
        Ok(())
    }

    #[test]
    fn strided_u16_input_ignores_padding_above_the_bit_depth() -> Result<()> {
        let mut config = Config::new(3, 2);
        config.bit_depth = BitDepth::Ten;
        let y = [1000, 900, 800, u16::MAX, 700, 600, 500];
        let frame = SourceFrame::from_u16(&config, 0, [(&y, 4), (&[0; 2], 2), (&[0; 2], 2)])?;
        let packed = [1000, 900, 800, 700, 600, 500];
        let planes = [(&packed[..], 3), (&[0; 2], 2), (&[0; 2], 2)];
        assert_eq!(frame.planes(), SourcePlanes::Ten(planes));
        assert_eq!(SourceFrame::new(&config, 0, frame.samples())?, frame);
        Ok(())
    }

    #[test]
    fn rejects_short_planes_and_bad_strides() {
        let config = Config::new(3, 2);
        let short = SourceFrame::from_u8(&config, 0, [(&[0; 6], 4), (&[0; 2], 2), (&[0; 2], 2)]);
        assert!(matches!(
            short,
            Err(Error::PlaneSizeMismatch { plane: 0, .. })
        ));
        let narrow = SourceFrame::from_u8(&config, 0, [(&[0; 6], 2), (&[0; 2], 2), (&[0; 2], 2)]);
        assert!(matches!(narrow, Err(Error::InvalidStride { plane: 0, .. })));
    }

    #[test]
    fn strided_u16_checks_layout_before_sample_values() {
        let config = Config::new(2, 2);
        let y = [u16::MAX; 4];
        let chroma = [0];
        let input = |stride| [(&y[..], 2), (&chroma[..], stride), (&chroma[..], 1)];
        assert!(matches!(
            SourceFrame::from_u16(&config, 0, input(0)),
            Err(Error::InvalidStride { plane: 1, .. })
        ));
        assert!(matches!(
            SourceFrame::from_u16(&config, 0, input(1)),
            Err(Error::SampleOutOfRange {
                plane: 0,
                sample: u16::MAX,
                ..
            })
        ));
    }

    #[test]
    fn first_invalid_sample_in_each_vector_lane() {
        let mut config = Config::new(37, 2);
        config.chroma = splot_recon::PixelFormat::Monochrome;
        for depth in [BitDepth::Eight, BitDepth::Ten] {
            config.bit_depth = depth;
            let max = depth.max_sample();
            for x in 0..37 {
                let mut y = [max; 80];
                y[37..40].fill(u16::MAX);
                y[40 + x..].fill(u16::MAX);
                y[40 + x] = max + 1;
                let input = [(&y[..77], 40), (&[], 0), (&[], 0)];
                let err = SourceFrame::from_u16(&config, 0, input).unwrap_err();
                assert!(
                    matches!(err, Error::SampleOutOfRange { plane: 0, sample, .. } if sample == max + 1)
                );
            }
        }
    }

    #[test]
    fn rejects_samples_above_the_bit_depth() {
        let mut config = Config::new(2, 4);
        for (bit_depth, max) in [(BitDepth::Eight, 255), (BitDepth::Ten, 1023)] {
            config.bit_depth = bit_depth;
            let planes = [vec![max; 8], vec![max, max + 1], vec![max + 2; 2]];
            let views = planes.each_ref().map(|plane| (&plane[..], plane.len() / 4));
            let views = [views[0], (views[1].0, 1), (views[2].0, 1)];
            for frame in [
                SourceFrame::from_u16(&config, 0, views),
                SourceFrame::new(&config, 0, planes.clone()),
            ] {
                let Err(Error::SampleOutOfRange {
                    plane,
                    sample,
                    max: limit,
                }) = frame
                else {
                    panic!("{bit_depth:?} accepts {}", max + 1);
                };
                assert_eq!((plane, sample, limit), (1, max + 1, max));
            }
        }
        let config = Config {
            bit_depth: BitDepth::Ten,
            ..Config::new(2, 2)
        };
        assert!(matches!(
            SourceFrame::from_u8(&config, 0, [(&[0; 4], 2), (&[0], 1), (&[0], 1)]),
            Err(Error::BitDepthMismatch { .. })
        ));
    }
}
