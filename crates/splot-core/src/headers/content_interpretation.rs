// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 content interpretation OBU syntax model (AV2 v1.0.0 § 5.15).
#![expect(
    missing_docs,
    reason = "the names without a description are the `ci_*` syntax elements of § 5.15"
)]

use crate::error::Result;
use crate::headers::sequence::{TimingInfo, parse_timing_info_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// `ci_scan_type_idc` (AV2 § 5.15 / § 6.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanTypeIdc(u8);
impl ScanTypeIdc {
    /// Creates a scan-type id from the 2-bit field.
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }
    /// Returns the raw `ci_scan_type_idc` value.
    pub const fn get(self) -> u8 {
        self.0
    }
    /// Returns `true` when `ci_scan_type_idc == 1` (progressive frame).
    pub const fn is_progressive_frame(self) -> bool {
        self.0 == 1
    }
}
pub_structs! {
    /// `ci_color_description_idc == 0` triple of H.273 code points (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ColorPrimariesTriple {
        pub color_primaries: u8, pub transfer_characteristics: u8, pub matrix_coefficients: u8,
    }
    /// `ci_color_description_present_flag` payload (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ColorDescription {
        pub color_description_idc: u32,
        /// Code points; `None` when `color_description_idc` selects a preset.
        pub primaries: Option<ColorPrimariesTriple>,
        pub full_range_flag: bool,
    }
    /// Derived color information for AV2 § 6.14 comparisons.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DerivedColorInfo {
        /// Signaled values, or those of the preset (Table 6.13); 2 is unspecified.
        pub code_points: ColorPrimariesTriple,
        /// `ci_full_range_flag`, or 0 when it is not signaled.
        pub full_range: bool,
    }
    /// `ci_chroma_sample_position_present_flag` payload (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ChromaSamplePosition {
        pub top: u32,
        /// Position in the bottom field; equal to `top` when it is not signaled.
        pub bottom: u32,
    }
    /// Explicit sample aspect ratio when `ci_aspect_ratio_idc == 255` (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ExtendedSampleAspectRatio { pub sar_width: u32, pub sar_height: u32 }
    /// `ci_aspect_ratio_info_present_flag` payload (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct AspectRatioInfo {
        pub aspect_ratio_idc: u8,
        /// Width and height of a sample; `None` when `aspect_ratio_idc` selects a preset.
        pub extended_sar: Option<ExtendedSampleAspectRatio>,
    }
    /// Parsed `content_interpretation_obu()` syntax (AV2 § 5.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ContentInterpretation {
        pub scan_type_idc: ScanTypeIdc, pub color_description: Option<ColorDescription>,
        pub chroma_sample_position: Option<ChromaSamplePosition>,
        pub aspect_ratio: Option<AspectRatioInfo>, pub timing_info: Option<TimingInfo>,
        pub reserved_2bit: u8,
    }
}
const UNSPECIFIED_COLOR_PRIMARIES: ColorPrimariesTriple = triple(2, 2, 2);
const fn triple(
    color_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: u8,
) -> ColorPrimariesTriple {
    ColorPrimariesTriple {
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
    }
}
impl DerivedColorInfo {
    /// Default color information when no color description is present (AV2 § 5.15).
    pub const UNSPECIFIED: Self = Self {
        code_points: UNSPECIFIED_COLOR_PRIMARIES,
        full_range: false,
    };
}
impl ColorDescription {
    /// Shortest description of `code_points` with `full_range_flag` (Table 6.13 preset or explicit).
    pub fn from_code_points(code_points: ColorPrimariesTriple, full_range_flag: bool) -> Self {
        (1..=5)
            .map(|id| Self {
                color_description_idc: id,
                primaries: None,
                full_range_flag,
            })
            .find(|p| p.derived().code_points == code_points)
            .unwrap_or(Self {
                color_description_idc: 0,
                primaries: Some(code_points),
                full_range_flag,
            })
    }
    /// Derived color information per AV2 § 6.14 (Table 6.13).
    pub fn derived(&self) -> DerivedColorInfo {
        let code_points = match self.color_description_idc {
            0 => self.primaries.unwrap_or(UNSPECIFIED_COLOR_PRIMARIES),
            1 => triple(1, 1, 1),
            2 => triple(9, 16, 9),
            3 => triple(9, 18, 9),
            4 => triple(1, 13, 0),
            5 => triple(1, 13, 5),
            _ => UNSPECIFIED_COLOR_PRIMARIES,
        };
        DerivedColorInfo {
            code_points,
            full_range: self.full_range_flag,
        }
    }
}
const ASPECT_RATIOS: [(u32, u32); 17] = [
    (0, 0),
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];
impl AspectRatioInfo {
    /// Shortest description of sample aspect ratio `width:height` (AV2 § 5.15).
    pub fn from_sample_aspect_ratio(width: u32, height: u32) -> Self {
        let explicit = Self {
            aspect_ratio_idc: 255,
            extended_sar: Some(ExtendedSampleAspectRatio {
                sar_width: width,
                sar_height: height,
            }),
        };
        (1..=16)
            .map(|id| Self {
                aspect_ratio_idc: id,
                extended_sar: None,
            })
            .find(|t| t.derived_sar() == explicit.derived_sar())
            .unwrap_or(explicit)
    }
    /// Derived normalized `(width, height)` sample aspect ratio (AV2 § 5.15).
    pub fn derived_sar(&self) -> Option<(u32, u32)> {
        let raw = if self.aspect_ratio_idc == 255 {
            self.extended_sar.map(|s| (s.sar_width, s.sar_height))
        } else {
            ASPECT_RATIOS
                .get(usize::from(self.aspect_ratio_idc))
                .copied()
        };
        raw.map(|(w, h)| normalize_sample_aspect_ratio(w, h))
    }
}
fn normalize_sample_aspect_ratio(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    (width / a, height / a)
}
impl ContentInterpretation {
    /// Progressive-frame OBU (`ci_scan_type_idc == 1`) with no optional payload.
    pub const fn progressive() -> Self {
        Self {
            scan_type_idc: ScanTypeIdc::from_bits(1),
            color_description: None,
            chroma_sample_position: None,
            aspect_ratio: None,
            timing_info: None,
            reserved_2bit: 0,
        }
    }
    /// Returns whether two declarations contain different known information.
    pub fn information_differs(&self, other: &Self) -> bool {
        self.scan_type_idc != other.scan_type_idc
            || self.chroma_sample_position != other.chroma_sample_position
            || self.timing_info != other.timing_info
            || self.derived_color() != other.derived_color()
            || matches!(
                (self.derived_sample_aspect_ratio(), other.derived_sample_aspect_ratio()),
                (Some(a), Some(b)) if a != b
            )
    }
    /// Derived color information, defaulting to [`DerivedColorInfo::UNSPECIFIED`].
    pub fn derived_color(&self) -> DerivedColorInfo {
        self.color_description
            .map_or(DerivedColorInfo::UNSPECIFIED, |c| c.derived())
    }
    /// Derived normalized sample aspect ratio, defaulting to `(0, 0)`.
    pub fn derived_sample_aspect_ratio(&self) -> Option<(u32, u32)> {
        self.aspect_ratio.map_or(Some((0, 0)), |a| a.derived_sar())
    }
}
noop_parsers! {
    /// Parses `content_interpretation_obu()` (AV2 § 5.15).
    parse_content_interpretation() -> ContentInterpretation => parse_content_interpretation_with_reader;
}
pub(crate) fn parse_content_interpretation_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<ContentInterpretation> {
    sr.in_struct("content_interpretation_obu", Some("5.15"), |sr| {
        sr_lets! { sr;
            u8(2) scan = "ci_scan_type_idc",
            flag color_present = "ci_color_description_present_flag",
            flag chroma_present = "ci_chroma_sample_position_present_flag",
            flag ar_present = "ci_aspect_ratio_info_present_flag",
            flag timing_present = "ci_timing_info_present_flag",
            u8(2) reserved_2bit = "ci_reserved_2bit",
        }
        let scan_type_idc = ScanTypeIdc::from_bits(scan);
        let color_description = if color_present {
            let idc = sr.read_rg("ci_color_description_idc", 2)?;
            let primaries = sr
                .read_rgb_u8(
                    idc == 0,
                    "ci_color_description_idc != 0",
                    [
                        "ci_color_primaries",
                        "ci_transfer_characteristics",
                        "ci_matrix_coefficients",
                    ],
                )?
                .map(|(p, t, m)| triple(p, t, m));
            Some(ColorDescription {
                color_description_idc: idc,
                primaries,
                full_range_flag: sr.read_flag("ci_full_range_flag")?,
            })
        } else {
            sr.absent(
                "ci_color_description_idc",
                "!ci_color_description_present_flag",
            );
            None
        };
        let chroma_sample_position = if chroma_present {
            let top = sr.read_uvlc("ci_chroma_sample_position_top")?;
            let bottom = if scan_type_idc.is_progressive_frame() {
                sr.inferred_u64(
                    "ci_chroma_sample_position_bottom",
                    "ci_scan_type_idc == 1",
                    u64::from(top),
                );
                top
            } else {
                sr.read_uvlc("ci_chroma_sample_position_bottom")?
            };
            Some(ChromaSamplePosition { top, bottom })
        } else {
            sr.absent(
                "ci_chroma_sample_position_top",
                "!ci_chroma_sample_position_present_flag",
            );
            None
        };
        let aspect_ratio = if ar_present {
            let aspect_ratio_idc = sr.read_bits_u8("ci_aspect_ratio_idc", 8)?;
            let extended_sar = if aspect_ratio_idc == 255 {
                Some(ExtendedSampleAspectRatio {
                    sar_width: sr.read_uvlc("ci_sar_width")?,
                    sar_height: sr.read_uvlc("ci_sar_height")?,
                })
            } else {
                sr.absents(
                    "ci_aspect_ratio_idc != 255",
                    &["ci_sar_width", "ci_sar_height"],
                );
                None
            };
            Some(AspectRatioInfo {
                aspect_ratio_idc,
                extended_sar,
            })
        } else {
            sr.absent("ci_aspect_ratio_idc", "!ci_aspect_ratio_info_present_flag");
            None
        };
        let timing_info = sr.read_if(timing_present, parse_timing_info_with_reader)?;
        Ok(ContentInterpretation {
            scan_type_idc,
            color_description,
            chroma_sample_position,
            aspect_ratio,
            timing_info,
            reserved_2bit,
        })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{Bits, parse_bits, reader_at_zero, tbits};
    fn parse_ci(f: impl FnOnce(&mut Bits)) -> Result<ContentInterpretation> {
        parse_bits(f, parse_content_interpretation)
    }
    #[test]
    fn parses_with_timing_info_present() {
        let ci = parse_ci(|b| tbits! { b; f(1, 2), raw("0001"), f(0, 2), f(1000, 32), f(30000, 32), bit(1), uvlc(1) }).unwrap();
        let t = ci.timing_info.unwrap();
        assert_eq!(
            (
                t.num_units_in_display_tick,
                t.time_scale,
                t.equal_picture_interval,
                t.num_ticks_per_picture_minus_1
            ),
            (1000, 30000, true, Some(1))
        );
    }
    #[test]
    fn parses_content_interpretation_fields_and_errors() {
        let ci = parse_ci(|b| tbits! { b; f(0, 2), raw("0000"), f(0, 2) }).unwrap();
        assert_eq!(
            (
                ci.scan_type_idc.get(),
                ci.reserved_2bit,
                ci.color_description,
                ci.chroma_sample_position,
                ci.aspect_ratio,
                ci.timing_info
            ),
            (0, 0, None, None, None, None)
        );
        assert_eq!(
            parse_ci(|b| tbits! { b; f(0, 2), raw("0000"), f(0b10, 2) })
                .unwrap()
                .reserved_2bit,
            0b10
        );
        let c = parse_ci(|b| tbits! { b; f(0, 2), raw("1000"), f(0, 2), rg(0, 2), f(1, 8), f(13, 8), f(6, 8), bit(1) }).unwrap().color_description.unwrap();
        assert_eq!(
            (c.color_description_idc, c.primaries, c.full_range_flag),
            (0, Some(triple(1, 13, 6)), true)
        );
        let c = parse_ci(|b| tbits! { b; f(0, 2), raw("1000"), f(0, 2), rg(2, 2), bit(0) })
            .unwrap()
            .color_description
            .unwrap();
        assert_eq!(
            (c.color_description_idc, c.primaries, c.full_range_flag),
            (2, None, false)
        );
        let ch = parse_ci(|b| tbits! { b; f(2, 2), raw("0100"), f(0, 2), uvlc(2), uvlc(5) })
            .unwrap()
            .chroma_sample_position
            .unwrap();
        assert_eq!((ch.top, ch.bottom), (2, 5));
        let ch = parse_ci(|b| tbits! { b; f(1, 2), raw("0100"), f(0, 2), uvlc(3) })
            .unwrap()
            .chroma_sample_position
            .unwrap();
        assert_eq!((ch.top, ch.bottom), (3, 3));
        let ar =
            parse_ci(|b| tbits! { b; f(0, 2), raw("0010"), f(0, 2), f(255, 8), uvlc(16), uvlc(9) })
                .unwrap()
                .aspect_ratio
                .unwrap();
        assert_eq!(
            (
                ar.aspect_ratio_idc,
                ar.extended_sar.map(|s| (s.sar_width, s.sar_height))
            ),
            (255, Some((16, 9)))
        );
        let ar = parse_ci(|b| tbits! { b; f(0, 2), raw("0010"), f(0, 2), f(1, 8) })
            .unwrap()
            .aspect_ratio
            .unwrap();
        assert_eq!((ar.aspect_ratio_idc, ar.extended_sar), (1, None));
        assert!(matches!(
            parse_content_interpretation(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_ci(|b| tbits! { b; f(0, 2), raw("0001"), f(0, 2), f(0xFFFF, 16) }),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_ci(|b| tbits! { b; f(0, 2), raw("0001"), f(0, 2), f(0, 32), f(1, 32), bit(0) }),
            Err(Error::InvalidSequenceHeader { .. })
        ));
    }
    #[test]
    fn shortest_descriptions_keep_the_derived_values() {
        for (cp, idc) in [
            (triple(1, 1, 1), 1),
            (triple(9, 16, 9), 2),
            (triple(1, 13, 5), 5),
        ] {
            let c = ColorDescription::from_code_points(cp, true);
            assert_eq!(
                (
                    c.color_description_idc,
                    c.primaries,
                    c.derived().code_points,
                    c.full_range_flag
                ),
                (idc, None, cp, true)
            );
        }
        let exp = ColorDescription::from_code_points(triple(9, 16, 0), false);
        assert_eq!(
            (exp.color_description_idc, exp.derived().code_points),
            (0, triple(9, 16, 0))
        );
        for (sar, idc) in [((1, 1), 1), ((8, 8), 1), ((80, 33), 9), ((4, 2), 16)] {
            let a = AspectRatioInfo::from_sample_aspect_ratio(sar.0, sar.1);
            assert_eq!((a.aspect_ratio_idc, a.extended_sar), (idc, None));
        }
        let ea = AspectRatioInfo::from_sample_aspect_ratio(5, 7);
        assert_eq!((ea.aspect_ratio_idc, ea.derived_sar()), (255, Some((5, 7))));
        let ci = ContentInterpretation::progressive();
        assert!(
            ci.scan_type_idc.is_progressive_frame()
                && ci.derived_color() == DerivedColorInfo::UNSPECIFIED
        );
    }
    #[test]
    fn derived_color_and_sar_normalization_cases() {
        let preset = |idc, full| {
            ColorDescription {
                color_description_idc: idc,
                primaries: None,
                full_range_flag: full,
            }
            .derived()
        };
        let explicit = |t, full| {
            ColorDescription {
                color_description_idc: 0,
                primaries: Some(t),
                full_range_flag: full,
            }
            .derived()
        };
        assert_eq!(preset(1, false), explicit(triple(1, 1, 1), false));
        for (idc, exp) in [
            (1, triple(1, 1, 1)),
            (2, triple(9, 16, 9)),
            (3, triple(9, 18, 9)),
            (4, triple(1, 13, 0)),
            (5, triple(1, 13, 5)),
        ] {
            assert_eq!(preset(idc, false).code_points, exp);
        }
        assert_ne!(preset(1, false), preset(2, false));
        assert_eq!(preset(50, true), explicit(triple(2, 2, 2), true));
        let ar_idc = |idc| {
            AspectRatioInfo {
                aspect_ratio_idc: idc,
                extended_sar: None,
            }
            .derived_sar()
        };
        let ar_ext = |w, h| {
            AspectRatioInfo {
                aspect_ratio_idc: 255,
                extended_sar: Some(ExtendedSampleAspectRatio {
                    sar_width: w,
                    sar_height: h,
                }),
            }
            .derived_sar()
        };
        assert_eq!(
            (ar_idc(1), ar_ext(1, 1), ar_ext(2, 2)),
            (Some((1, 1)), Some((1, 1)), Some((1, 1)))
        );
        assert_eq!(
            (ar_idc(2), ar_idc(17), ar_ext(0, 1)),
            (Some((12, 11)), None, ar_idc(0))
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn content_interpretation_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = parse_content_interpretation(&mut reader_at_zero(&data));
        }
    }
}
