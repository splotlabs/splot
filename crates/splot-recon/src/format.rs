// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2-derived decoded output format facts.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::error::ovf;
use crate::{PlaneSize, ReconError, Result};

/// AV2 decoded sample bit depth from § 6.4.1 Table 6.3.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BitDepth {
    /// 8-bit decoded output samples.
    Eight,
    /// 10-bit decoded output samples.
    Ten,
}
impl BitDepth {
    crate::pub_getters! {
        "Converts AV2 § 6.4.1 `bit_depth_idc` into a bit-depth value."
        const fn from_av2_bit_depth_idc(idc: u8) -> Result<Self> => match idc { 0 => Ok(Self::Ten), 1 => Ok(Self::Eight), _ => Err(ReconError::UnsupportedBitDepthIdc { idc }) };
        "Returns the number of significant bits per decoded sample." const fn bits(self) -> u8 => match self { Self::Eight => 8, Self::Ten => 10 };
        "Returns the maximum legal decoded sample value for this bit depth." const fn max_sample(self) -> u16 => match self { Self::Eight => 255, Self::Ten => 1023 };
    }
}

/// AV2 decoded output chroma format from § 6.4.1 Table 6.2.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PixelFormat {
    /// Monochrome output, AV2 `CHROMA_FORMAT_400`.
    Monochrome,
    /// YUV 4:2:0 output, AV2 `CHROMA_FORMAT_420`.
    Yuv420,
    /// YUV 4:2:2 output, AV2 `CHROMA_FORMAT_422`.
    Yuv422,
    /// YUV 4:4:4 output, AV2 `CHROMA_FORMAT_444`.
    Yuv444,
}
impl PixelFormat {
    crate::pub_getters! {
        "Converts AV2 § 6.4.1 `chroma_format_idc` into a pixel format."
        const fn from_av2_chroma_format_idc(idc: u8) -> Result<Self> => match idc { 0 => Ok(Self::Yuv420), 1 => Ok(Self::Monochrome), 2 => Ok(Self::Yuv444), 3 => Ok(Self::Yuv422), _ => Err(ReconError::UnsupportedChromaFormatIdc { idc }) };
        "Returns the AV2 § 6.4.1 `chroma_format_idc` value."
        const fn chroma_format_idc(self) -> u8 => match self { Self::Yuv420 => 0, Self::Monochrome => 1, Self::Yuv444 => 2, Self::Yuv422 => 3 };
        "Returns AV2 § 6.4.1 `SubsamplingX`." const fn subsampling_x(self) -> u8 => if matches!(self, Self::Yuv444) { 0 } else { 1 };
        "Returns AV2 § 6.4.1 `SubsamplingY`." const fn subsampling_y(self) -> u8 => if matches!(self, Self::Monochrome | Self::Yuv420) { 1 } else { 0 };
        "Returns the `(subsampling_x, subsampling_y)` shift for `plane`."
        #[must_use] const fn plane_subsampling(self, plane: PlaneId) -> (u8, u8) => match plane { PlaneId::Y => (0, 0), PlaneId::U | PlaneId::V => (self.subsampling_x(), self.subsampling_y()) };
        "Returns the stable format label (`monochrome`, `yuv420`, `yuv422`, `yuv444`)."
        #[must_use] const fn as_str(self) -> &'static str => match self { Self::Monochrome => "monochrome", Self::Yuv420 => "yuv420", Self::Yuv422 => "yuv422", Self::Yuv444 => "yuv444" };
        "Returns whether AV2 § 6.4.1 `Monochrome` is true." const fn is_monochrome(self) -> bool => matches!(self, Self::Monochrome);
        "Returns AV2 § 6.4.1 `NumPlanes`." const fn num_planes(self) -> usize => if self.is_monochrome() { 1 } else { 3 };
        "Derives the § 7.21.2 chroma output size from a visible luma size."
        fn chroma_size(self, luma: PlaneSize) -> Result<Option<PlaneSize>> => {
            if self.is_monochrome() { return Ok(None); }
            let dim = |val: usize, sub: u8, ctx| { let sh = usize::from(sub); val.checked_add(sh).map(|n| n >> sh).ok_or(ovf(ctx)) };
            PlaneSize::new(dim(luma.width(), self.subsampling_x(), "chroma width")?, dim(luma.height(), self.subsampling_y(), "chroma height")?).map(Some)
        };
    }
}

/// Decoded output plane identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PlaneId {
    /// Luma plane.
    Y,
    /// Blue-difference chroma plane.
    U,
    /// Red-difference chroma plane.
    V,
}
impl PlaneId {
    crate::pub_getters! {
        "Returns the canonical plane order index: Y = 0, U = 1, V = 2." const fn index(self) -> usize => match self { Self::Y => 0, Self::U => 1, Self::V => 2 };
        "Returns the canonical plane name." const fn name(self) -> &'static str => match self { Self::Y => "Y", Self::U => "U", Self::V => "V" };
    }
    #[inline]
    pub(crate) fn select<P>(self, y: P, u: Option<P>, v: Option<P>) -> Option<P> {
        match self {
            Self::Y => Some(y),
            Self::U => u,
            Self::V => v,
        }
    }
}

mod private {
    use crate::{PlaneSlice, ReconSample};
    pub trait Sealed {
        fn planes_u8<'a, 's, const N: usize>(
            _v: &'s [PlaneSlice<'a, Self>; N],
        ) -> Option<&'s [PlaneSlice<'a, u8>; N]>
        where
            Self: ReconSample,
        {
            None
        }
        fn planes_u16<'a, 's, const N: usize>(
            _v: &'s [PlaneSlice<'a, Self>; N],
        ) -> Option<&'s [PlaneSlice<'a, u16>; N]>
        where
            Self: ReconSample,
        {
            None
        }
        fn rows_u8<'a>(_rows: &'a [&'a [Self]]) -> Option<&'a [&'a [u8]]>
        where
            Self: Sized,
        {
            None
        }
        fn rows_u16<'a>(_rows: &'a [&'a [Self]]) -> Option<&'a [&'a [u16]]>
        where
            Self: Sized,
        {
            None
        }
    }
    impl Sealed for u8 {
        fn planes_u8<'a, 's, const N: usize>(
            v: &'s [PlaneSlice<'a, Self>; N],
        ) -> Option<&'s [PlaneSlice<'a, u8>; N]> {
            Some(v)
        }
        fn rows_u8<'a>(rows: &'a [&'a [Self]]) -> Option<&'a [&'a [u8]]> {
            Some(rows)
        }
    }
    impl Sealed for u16 {
        fn planes_u16<'a, 's, const N: usize>(
            v: &'s [PlaneSlice<'a, Self>; N],
        ) -> Option<&'s [PlaneSlice<'a, u16>; N]> {
            Some(v)
        }
        fn rows_u16<'a>(rows: &'a [&'a [Self]]) -> Option<&'a [&'a [u16]]> {
            Some(rows)
        }
    }
}

/// Sealed decoded sample storage type supported by `splot-recon`.
pub trait ReconSample:
    crate::plane_pool::PooledPlaneSamples + private::Sealed + Copy + Default + Send + Sync + 'static
{
    /// Human-readable Rust type name used in diagnostics.
    const TYPE_NAME: &'static str;
    /// Maximum value representable by this storage type.
    const MAX_VALUE: u16;
    /// Converts the sample to `u16` for bit-depth range validation.
    fn to_u16(self) -> u16;
    /// Converts a decoded sample value into this storage type.
    fn try_from_u16(value: u16) -> Result<Self>;
    /// Returns whether this storage type can represent `bit_depth`.
    fn supports_bit_depth(bd: BitDepth) -> bool {
        Self::MAX_VALUE >= bd.max_sample()
    }
    /// Reinterprets a sample slice as `u16` storage when `Self` is `u16`.
    fn u16_slice(_s: &[Self]) -> Option<&[u16]> {
        None
    }
    /// Reinterprets a mutable sample slice as `u16` storage when `Self` is `u16`.
    fn u16_slice_mut(_s: &mut [Self]) -> Option<&mut [u16]> {
        None
    }
    /// Tags a frame's retired plane buffers with this storage depth.
    fn retire_planes(s: crate::FramePlaneSamples<Self>) -> crate::RetiredFramePlanes;
    /// Takes back buffers of this storage depth, leaving any of another depth.
    fn reclaim_planes(r: &mut crate::RetiredFramePlanes) -> crate::FramePlaneSamples<Self>;
    /// Reinterprets a mutable sample slice as `u8` storage when `Self` is `u8`.
    fn u8_slice_mut(_s: &mut [Self]) -> Option<&mut [u8]> {
        None
    }
    /// Reinterprets a sample slice as `u8` storage when `Self` is `u8`.
    fn u8_slice(_s: &[Self]) -> Option<&[u8]> {
        None
    }
    /// This storage depth's buffer of a pair kept for both depths.
    fn depth_vec<'a>(eight: &'a mut Vec<u8>, ten: &'a mut Vec<u16>) -> &'a mut Vec<Self>;
}

macro_rules! impl_recon_sample {
    ($ty:ty, $name:literal, $max:expr, $var:ident, $take:ident, $sl:ident, $slm:ident,
     |$s:ident| $to:expr, |$v:ident| $from:expr, |$e:ident, $t:ident| $dv:expr) => {
        impl ReconSample for $ty {
            const TYPE_NAME: &'static str = $name;
            const MAX_VALUE: u16 = $max;
            fn retire_planes(s: crate::FramePlaneSamples<Self>) -> crate::RetiredFramePlanes { crate::RetiredFramePlanes::$var(s) }
            fn reclaim_planes(r: &mut crate::RetiredFramePlanes) -> crate::FramePlaneSamples<Self> { r.$take() }
            fn to_u16($s) -> u16 { $to }
            fn try_from_u16($v: u16) -> Result<Self> { $from }
            fn $sl(s: &[Self]) -> Option<&[$ty]> { Some(s) }
            fn $slm(s: &mut [Self]) -> Option<&mut [$ty]> { Some(s) }
            fn depth_vec<'a>($e: &'a mut Vec<u8>, $t: &'a mut Vec<u16>) -> &'a mut Vec<Self> { $dv }
        }
    };
}
impl_recon_sample!(
    u8,
    "u8",
    u8::MAX as u16,
    Eight,
    take_eight,
    u8_slice,
    u8_slice_mut,
    |self| u16::from(self),
    |value| u8::try_from(value).map_err(|_| ReconError::SampleValueUnsupportedStorage {
        sample_type: Self::TYPE_NAME,
        value,
        max: Self::MAX_VALUE
    }),
    |eight, _ten| eight
);
impl_recon_sample!(
    u16,
    "u16",
    u16::MAX,
    Ten,
    take_ten,
    u16_slice,
    u16_slice_mut,
    |self| self,
    |value| Ok(value),
    |_eight, ten| ten
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tables_and_sample_conversions_match_spec() {
        assert_eq!(
            (
                BitDepth::from_av2_bit_depth_idc(0),
                BitDepth::from_av2_bit_depth_idc(1)
            ),
            (Ok(BitDepth::Ten), Ok(BitDepth::Eight))
        );
        assert!(matches!(
            BitDepth::from_av2_bit_depth_idc(2),
            Err(ReconError::UnsupportedBitDepthIdc { idc: 2 })
        ));
        assert_eq!(
            (
                BitDepth::Eight.bits(),
                BitDepth::Ten.bits(),
                BitDepth::Eight.max_sample(),
                BitDepth::Ten.max_sample()
            ),
            (8, 10, 255, 1023)
        );
        assert_eq!(
            (u8::try_from_u16(255), u16::try_from_u16(1023)),
            (Ok(255), Ok(1023))
        );
        assert!(matches!(
            u8::try_from_u16(256),
            Err(ReconError::SampleValueUnsupportedStorage {
                sample_type: "u8",
                value: 256,
                max: 255
            })
        ));
        let sz = |w, h| PlaneSize::new(w, h).unwrap();
        let luma = sz(5, 3);
        for (idc, fmt, sub, planes, chroma) in [
            (0, PixelFormat::Yuv420, (1, 1), 3, Some(sz(3, 2))),
            (1, PixelFormat::Monochrome, (1, 1), 1, None),
            (2, PixelFormat::Yuv444, (0, 0), 3, Some(sz(5, 3))),
            (3, PixelFormat::Yuv422, (1, 0), 3, Some(sz(3, 3))),
        ] {
            assert_eq!(PixelFormat::from_av2_chroma_format_idc(idc), Ok(fmt));
            assert_eq!(
                (fmt.subsampling_x(), fmt.subsampling_y(), fmt.num_planes()),
                (sub.0, sub.1, planes)
            );
            assert_eq!(fmt.chroma_size(luma), Ok(chroma));
        }
        assert!(matches!(
            PixelFormat::from_av2_chroma_format_idc(4),
            Err(ReconError::UnsupportedChromaFormatIdc { idc: 4 })
        ));
    }
}
