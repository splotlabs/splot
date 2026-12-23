// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned source frames: three tightly packed `u16` planes for every bit depth;
//! the chroma planes of a monochrome frame are empty.

use splot_recon::{BitDepth, DecodedFrame, Plane, PlaneId, PlaneSize, ReconSample};

use crate::config::Config;
use crate::error::{Error, Result};

/// The samples of a source plane, their stride and the visible size.
pub(crate) type PlaneView<'a> = (&'a [u16], usize, PlaneSize);

/// One input frame. Its plane sizes and bit depth come from the [`Config`] it was
/// built for, and every sample is in range for that bit depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFrame {
    pts: u64,
    key_frame: bool,
    bit_depth: BitDepth,
    sizes: [PlaneSize; 3],
    plane_count: u8,
    planes: [Vec<u16>; 3],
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
        let (sizes, plane_count) = config.with_plane_sizes(pack_plane_sizes)?;
        let active = &sizes[..usize::from(plane_count)];
        let max = config.bit_depth.max_sample();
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
            check_samples(samples, plane, max)?;
        }
        Ok(Self {
            pts,
            key_frame: false,
            bit_depth: config.bit_depth,
            sizes,
            plane_count,
            planes,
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
        Self::from_strided(config, pts, planes)
    }

    /// Copies strided 16-bit planes given as `(samples, stride)`. Monochrome
    /// ignores the U and V planes.
    ///
    /// # Errors
    /// Returns [`Error::InvalidStride`] or [`Error::PlaneSizeMismatch`] for a
    /// bad stride or a short plane, [`Error::SampleOutOfRange`] for a visible
    /// sample above the bit depth, or a configuration error from [`Config::plane_sizes`].
    pub fn from_u16(config: &Config, pts: u64, planes: [(&[u16], usize); 3]) -> Result<Self> {
        Self::from_strided(config, pts, planes)
    }

    fn from_strided<T: ReconSample>(
        config: &Config,
        pts: u64,
        planes: [(&[T], usize); 3],
    ) -> Result<Self> {
        let (sizes, plane_count) = config.with_plane_sizes(pack_plane_sizes)?;
        let active = &sizes[..usize::from(plane_count)];
        let mut owned: [Vec<u16>; 3] = Default::default();
        for (plane, ((samples, stride), size)) in planes.into_iter().zip(active.iter()).enumerate()
        {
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
            let mut packed = Vec::with_capacity(width * height);
            for row in samples.chunks(stride).take(height) {
                packed.extend(row[..width].iter().copied().map(T::to_u16));
            }
            owned[plane] = packed;
        }
        let max = config.bit_depth.max_sample();
        if T::MAX_VALUE > max {
            for (plane, samples) in owned.iter().enumerate() {
                check_samples(samples, plane, max)?;
            }
        }
        Ok(Self {
            pts,
            key_frame: false,
            bit_depth: config.bit_depth,
            sizes,
            plane_count,
            planes: owned,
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
    pub fn planes(&self) -> &[Vec<u16>; 3] {
        &self.planes
    }

    /// The view of each plane the frame has.
    pub(crate) fn views(&self) -> [Option<PlaneView<'_>>; 3] {
        core::array::from_fn(|p| {
            let size = *self.plane_sizes().get(p)?;
            Some((self.planes[p].as_slice(), size.width(), size))
        })
    }

    /// The frame with the planes `planes`, which have its plane sizes and
    /// sample range.
    pub(crate) fn with_planes(&self, planes: [Vec<u16>; 3]) -> Self {
        Self {
            pts: self.pts,
            key_frame: self.key_frame,
            bit_depth: self.bit_depth,
            sizes: self.sizes,
            plane_count: self.plane_count,
            planes,
        }
    }
}

fn check_samples(samples: &[u16], plane: usize, max: u16) -> Result<()> {
    if let Some(&sample) = samples.iter().find(|&&sample| sample > max) {
        return Err(Error::SampleOutOfRange { plane, sample, max });
    }
    Ok(())
}

/// The visible samples of each plane, packed like [`SourceFrame`] planes.
pub(crate) fn visible_planes<T: ReconSample>(frame: &DecodedFrame<T>) -> [Vec<u16>; 3] {
    [PlaneId::Y, PlaneId::U, PlaneId::V].map(|id| {
        let rows = frame.plane(id).into_iter().flat_map(Plane::visible_rows);
        rows.flatten().map(|sample| sample.to_u16()).collect()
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
        assert_eq!(frame.planes()[0], [1, 2, 3, 4, 5, 6]);
        assert_eq!(frame.planes()[1], [8, 8]);
        assert_eq!(frame.pts(), 7);
        Ok(())
    }

    #[test]
    fn strided_u16_input_ignores_padding_above_the_bit_depth() -> Result<()> {
        let mut config = Config::new(3, 2);
        config.bit_depth = BitDepth::Ten;
        let y = [1000, 900, 800, u16::MAX, 700, 600, 500];
        let frame = SourceFrame::from_u16(&config, 0, [(&y, 4), (&[0; 2], 2), (&[0; 2], 2)])?;
        assert_eq!(frame.planes()[0], [1000, 900, 800, 700, 600, 500]);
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
    fn rejects_samples_above_the_bit_depth() {
        let mut config = Config::new(2, 2);
        config.bit_depth = BitDepth::Ten;
        let planes = [vec![1023; 4], vec![1024], vec![0]];
        assert!(matches!(
            SourceFrame::new(&config, 0, planes),
            Err(Error::SampleOutOfRange {
                plane: 1,
                sample: 1024,
                max: 1023
            })
        ));
        assert!(matches!(
            SourceFrame::from_u8(&config, 0, [(&[0; 4], 2), (&[0], 1), (&[0], 1)]),
            Err(Error::BitDepthMismatch { .. })
        ));
    }
}
