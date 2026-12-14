// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 content interpretation OBU syntax model (AV2 v1.0.0 § 5.15).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::{TimingInfo, parse_timing_info_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};

/// `ci_scan_type_idc` (AV2 v1.0.0 § 5.15 / § 6.14): how to interpret pictures in a CVS in terms of progressive or interlace samples (0 unspecified, 1 progressive frame, 2 interlace field, 3 interlace complementary field-pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanTypeIdc(u8);

impl ScanTypeIdc {
    /// Creates a scan-type id from a value already known to fit the 2-bit field.
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Returns the raw `ci_scan_type_idc` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// `true` when `ci_scan_type_idc == 1` (progressive frame). When false, the content-interpretation OBU codes a separate bottom chroma sample position (AV2 § 5.15).
    #[must_use]
    pub const fn is_progressive_frame(self) -> bool {
        self.0 == 1
    }
}

/// The `ci_color_description_idc == 0` triple of H.273 code points (AV2 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorPrimariesTriple {
    /// `ci_color_primaries` (`f(8)`).
    pub color_primaries: u8,
    /// `ci_transfer_characteristics` (`f(8)`).
    pub transfer_characteristics: u8,
    /// `ci_matrix_coefficients` (`f(8)`).
    pub matrix_coefficients: u8,
}

/// `ci_color_description_present_flag` payload (AV2 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorDescription {
    /// `ci_color_description_idc` (`rg(2)`).
    pub color_description_idc: u32,
    /// Present only when `ci_color_description_idc == 0`.
    pub primaries: Option<ColorPrimariesTriple>,
    /// `ci_full_range_flag` (`f(1)`).
    pub full_range_flag: bool,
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

/// Derived color information for AV2 § 6.14 "same information" comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedColorInfo {
    /// The H.273 code points: the explicit triple for `idc == 0`, the Table 6.13 preset for `idc` in `1..=5`, or the unspecified `(2, 2, 2)` for a reserved `idc` (`6..=127`), which decoders ignore.
    pub code_points: ColorPrimariesTriple,
    /// `ci_full_range_flag`.
    pub full_range: bool,
}

impl DerivedColorInfo {
    /// The derived color information when no color description is present (AV2 § 5.15: `ci_color_*` default to `*_UNSPECIFIED` and `ci_full_range_flag` to 0).
    pub const UNSPECIFIED: Self = Self {
        code_points: UNSPECIFIED_COLOR_PRIMARIES,
        full_range: false,
    };
}

impl ColorDescription {
    /// The shortest description of the H.273 `code_points` with `full_range_flag`: the Table 6.13 preset id whose triple they equal, else the explicit triple.
    #[must_use]
    pub fn from_code_points(code_points: ColorPrimariesTriple, full_range_flag: bool) -> Self {
        let preset = |color_description_idc| Self {
            color_description_idc,
            primaries: None,
            full_range_flag,
        };
        (1..=5)
            .map(preset)
            .find(|preset| preset.derived().code_points == code_points)
            .unwrap_or(Self {
                color_description_idc: 0,
                primaries: Some(code_points),
                full_range_flag,
            })
    }

    /// Returns the derived color information per AV2 § 6.14 (Table 6.13): the explicit values for `idc == 0`, the preset triple for `idc` in `1..=5`, or the unspecified `(2, 2, 2)` for a reserved `idc` (`6..=127`), which decoders ignore (so it carries the same color information as an absent or explicitly unspecified description).
    #[must_use]
    pub fn derived(&self) -> DerivedColorInfo {
        let code_points = match self.color_description_idc {
            0 => self.primaries.unwrap_or(UNSPECIFIED_COLOR_PRIMARIES),
            1 => triple(1, 1, 1),             // BT.709 SDR
            2 => triple(9, 16, 9),            // BT.2100 PQ
            3 => triple(9, 18, 9),            // BT.2100 HLG
            4 => triple(1, 13, 0),            // sRGB
            5 => triple(1, 13, 5),            // sYCC
            _ => UNSPECIFIED_COLOR_PRIMARIES, // 6..=127 reserved -> ignored by decoders
        };
        DerivedColorInfo {
            code_points,
            full_range: self.full_range_flag,
        }
    }
}

/// `ci_chroma_sample_position_present_flag` payload (AV2 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromaSamplePosition {
    /// `ci_chroma_sample_position_top` (`uvlc()`).
    pub top: u32,
    /// `ci_chroma_sample_position_bottom`; equals [`Self::top`] when `ci_scan_type_idc == 1`.
    pub bottom: u32,
}

/// Explicit sample aspect ratio when `ci_aspect_ratio_idc == 255` (AV2 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtendedSampleAspectRatio {
    /// `ci_sar_width` (`uvlc()`).
    pub sar_width: u32,
    /// `ci_sar_height` (`uvlc()`).
    pub sar_height: u32,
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

/// `ci_aspect_ratio_info_present_flag` payload (AV2 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AspectRatioInfo {
    /// `ci_aspect_ratio_idc` (`f(8)`).
    pub aspect_ratio_idc: u8,
    /// Present only when `ci_aspect_ratio_idc == 255`; otherwise the SAR is looked up in `Aspect_Ratio_Width`/`Aspect_Ratio_Height`.
    pub extended_sar: Option<ExtendedSampleAspectRatio>,
}

impl AspectRatioInfo {
    /// The shortest description of the sample aspect ratio `width:height`: the `ci_aspect_ratio_idc` in `1..=16` whose ratio it equals, else the explicit pair (AV2 § 5.15). A zero term is the unspecified ratio.
    #[must_use]
    pub fn from_sample_aspect_ratio(width: u32, height: u32) -> Self {
        let table = |aspect_ratio_idc| Self {
            aspect_ratio_idc,
            extended_sar: None,
        };
        let explicit = Self {
            aspect_ratio_idc: 255,
            extended_sar: Some(ExtendedSampleAspectRatio {
                sar_width: width,
                sar_height: height,
            }),
        };
        (1..=16)
            .map(table)
            .find(|table| table.derived_sar() == explicit.derived_sar())
            .unwrap_or(explicit)
    }

    /// Returns the derived sample aspect ratio as a *normalized* `(width, height)` ratio (AV2 § 5.15): the explicit SAR for `ci_aspect_ratio_idc == 255`, the `Aspect_Ratio_Width`/`Aspect_Ratio_Height` entry for `idc` in `0..=16`, or `None` for a reserved `idc` (`17..=254`, which is itself a § 6.14 conformance violation flagged elsewhere).
    #[must_use]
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
    let divisor = gcd(width, height);
    (width / divisor, height / divisor)
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// Parsed `content_interpretation_obu()` syntax (AV2 v1.0.0 § 5.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentInterpretation {
    /// `ci_scan_type_idc`.
    pub scan_type_idc: ScanTypeIdc,
    /// `ci_color_description_present_flag` payload, when present.
    pub color_description: Option<ColorDescription>,
    /// `ci_chroma_sample_position_present_flag` payload, when present.
    pub chroma_sample_position: Option<ChromaSamplePosition>,
    /// `ci_aspect_ratio_info_present_flag` payload, when present.
    pub aspect_ratio: Option<AspectRatioInfo>,
    /// `ci_timing_info_present_flag` payload, when present.
    pub timing_info: Option<TimingInfo>,
    /// `ci_reserved_2bit`; AV2 § 6.14 requires this to be 0 (the value is otherwise ignored by a decoder).
    pub reserved_2bit: u8,
}

impl ContentInterpretation {
    /// A progressive-frame OBU (`ci_scan_type_idc == 1`) with no optional payload.
    #[must_use]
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
    #[must_use]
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

    /// Returns the derived color information, resolving an absent color description to its § 5.15 default (`*_UNSPECIFIED`, full range 0). Suitable for § 6.14 "same information" comparisons across OBUs regardless of how (or whether) the color description is signalled.
    #[must_use]
    pub fn derived_color(&self) -> DerivedColorInfo {
        self.color_description
            .map_or(DerivedColorInfo::UNSPECIFIED, |c| c.derived())
    }

    /// Returns the derived sample aspect ratio (normalized, see [`AspectRatioInfo::derived_sar`]), resolving an absent aspect ratio to the unspecified `(0, 0)`. Returns `None` only for a reserved `ci_aspect_ratio_idc` (`17..=254`), which is itself a § 6.14 conformance violation flagged elsewhere.
    #[must_use]
    pub fn derived_sample_aspect_ratio(&self) -> Option<(u32, u32)> {
        self.aspect_ratio.map_or(Some((0, 0)), |a| a.derived_sar())
    }
}

/// Parses `content_interpretation_obu()` (AV2 v1.0.0 § 5.15).
///
/// # Errors
/// Returns descriptor errors (`rg`/`uvlc`), the local timing-range [`Error::InvalidSequenceHeader`](crate::error::Error::InvalidSequenceHeader) violations from `parse_timing_info()`, or [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_content_interpretation(reader: &mut BitReader<'_>) -> Result<ContentInterpretation> {
    SyntaxReader::with_noop(reader, |sr| parse_content_interpretation_with_reader(sr))
}

pub(crate) fn parse_content_interpretation_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<ContentInterpretation> {
    sr.in_struct("content_interpretation_obu", Some("5.15"), |sr| {
        let scan_type_idc = ScanTypeIdc::from_bits(sr.read_bits_u8("ci_scan_type_idc", 2)?);
        let color_description_present_flag = sr.read_flag("ci_color_description_present_flag")?;
        let chroma_sample_position_present_flag =
            sr.read_flag("ci_chroma_sample_position_present_flag")?;
        let aspect_ratio_info_present_flag = sr.read_flag("ci_aspect_ratio_info_present_flag")?;
        let timing_info_present_flag = sr.read_flag("ci_timing_info_present_flag")?;
        let reserved_2bit = sr.read_bits_u8("ci_reserved_2bit", 2)?;
        let color_description = if color_description_present_flag {
            let color_description_idc = sr.read_rg("ci_color_description_idc", 2)?;
            let primaries = sr
                .read_rgb_u8(
                    color_description_idc == 0,
                    "ci_color_description_idc != 0",
                    [
                        "ci_color_primaries",
                        "ci_transfer_characteristics",
                        "ci_matrix_coefficients",
                    ],
                )?
                .map(|(p, t, m)| triple(p, t, m));
            let full_range_flag = sr.read_flag("ci_full_range_flag")?;
            Some(ColorDescription {
                color_description_idc,
                primaries,
                full_range_flag,
            })
        } else {
            sr.absent(
                "ci_color_description_idc",
                "!ci_color_description_present_flag",
            );
            None
        };
        let chroma_sample_position = if chroma_sample_position_present_flag {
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
        let aspect_ratio = if aspect_ratio_info_present_flag {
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
        let timing_info = sr.read_if(timing_info_present_flag, parse_timing_info_with_reader)?;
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
        let ci = parse_ci(|b| {
            tbits! { b; f(1, 2), raw("0001"), f(0, 2), f(1000, 32), f(30000, 32), bit(1), uvlc(1) }
        })
        .unwrap();
        let t = ci.timing_info.unwrap();
        assert_eq!(
            (
                t.num_units_in_display_tick,
                t.time_scale,
                t.equal_picture_interval,
                t.num_ticks_per_picture_minus_1
            ),
            (1000, 30000, true, Some(1)),
        );
    }

    #[test]
    fn parses_content_interpretation_fields_and_errors() {
        let ci = parse_ci(|b| {
            tbits! { b; f(0, 2), raw("0000"), f(0, 2) }
        })
        .unwrap();
        assert_eq!((ci.scan_type_idc.get(), ci.reserved_2bit), (0, 0));
        assert!(
            ci.color_description.is_none()
                && ci.chroma_sample_position.is_none()
                && ci.aspect_ratio.is_none()
                && ci.timing_info.is_none()
        );

        let ci = parse_ci(|b| {
            tbits! { b; f(0, 2), raw("0000"), f(0b10, 2) }
        })
        .unwrap();
        assert_eq!(ci.reserved_2bit, 0b10);

        let ci = parse_ci(|b| { tbits! { b; f(0, 2), raw("1000"), f(0, 2), rg(0, 2), f(1, 8), f(13, 8), f(6, 8), bit(1) } }).unwrap();
        let c = ci.color_description.unwrap();
        assert_eq!(
            (c.color_description_idc, c.primaries, c.full_range_flag),
            (0, Some(triple(1, 13, 6)), true)
        );

        let ci = parse_ci(|b| {
            tbits! { b; f(0, 2), raw("1000"), f(0, 2), rg(2, 2), bit(0) }
        })
        .unwrap();
        let c = ci.color_description.unwrap();
        assert_eq!(
            (c.color_description_idc, c.primaries, c.full_range_flag),
            (2, None, false)
        );

        let ci = parse_ci(|b| {
            tbits! { b; f(2, 2), raw("0100"), f(0, 2), uvlc(2), uvlc(5) }
        })
        .unwrap();
        let ch = ci.chroma_sample_position.unwrap();
        assert_eq!((ch.top, ch.bottom), (2, 5));

        let ci = parse_ci(|b| {
            tbits! { b; f(1, 2), raw("0100"), f(0, 2), uvlc(3) }
        })
        .unwrap();
        let ch = ci.chroma_sample_position.unwrap();
        assert_eq!((ch.top, ch.bottom), (3, 3));

        let ci = parse_ci(|b| {
            tbits! { b; f(0, 2), raw("0010"), f(0, 2), f(255, 8), uvlc(16), uvlc(9) }
        })
        .unwrap();
        let ar = ci.aspect_ratio.unwrap();
        assert_eq!(
            (
                ar.aspect_ratio_idc,
                ar.extended_sar.map(|s| (s.sar_width, s.sar_height))
            ),
            (255, Some((16, 9)))
        );

        let ci = parse_ci(|b| {
            tbits! { b; f(0, 2), raw("0010"), f(0, 2), f(1, 8) }
        })
        .unwrap();
        let ar = ci.aspect_ratio.unwrap();
        assert_eq!((ar.aspect_ratio_idc, ar.extended_sar), (1, None));

        assert!(matches!(
            parse_content_interpretation(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_ci(|b| {
                tbits! { b; f(0, 2), raw("0001"), f(0, 2), f(0xFFFF, 16) }
            }),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_ci(|b| {
                tbits! { b; f(0, 2), raw("0001"), f(0, 2), f(0, 32), f(1, 32), bit(0) }
            }),
            Err(Error::InvalidSequenceHeader { .. })
        ));
    }

    #[test]
    fn shortest_descriptions_keep_the_derived_values() {
        for (code_points, idc) in [
            (triple(1, 1, 1), 1),
            (triple(9, 16, 9), 2),
            (triple(1, 13, 5), 5),
        ] {
            let color = ColorDescription::from_code_points(code_points, true);
            assert_eq!(
                (
                    color.color_description_idc,
                    color.primaries,
                    color.derived().code_points,
                    color.full_range_flag
                ),
                (idc, None, code_points, true)
            );
        }
        let explicit = ColorDescription::from_code_points(triple(9, 16, 0), false);
        assert_eq!(
            (
                explicit.color_description_idc,
                explicit.derived().code_points
            ),
            (0, triple(9, 16, 0))
        );
        for (sar, idc) in [((1, 1), 1), ((8, 8), 1), ((80, 33), 9), ((4, 2), 16)] {
            let aspect = AspectRatioInfo::from_sample_aspect_ratio(sar.0, sar.1);
            assert_eq!((aspect.aspect_ratio_idc, aspect.extended_sar), (idc, None));
        }
        let explicit_ar = AspectRatioInfo::from_sample_aspect_ratio(5, 7);
        assert_eq!(
            (explicit_ar.aspect_ratio_idc, explicit_ar.derived_sar()),
            (255, Some((5, 7)))
        );
        let ci = ContentInterpretation::progressive();
        assert!(
            ci.scan_type_idc.is_progressive_frame()
                && ci.derived_color() == DerivedColorInfo::UNSPECIFIED
        );
    }

    #[test]
    fn derived_color_and_sar_normalization_cases() {
        let preset_cd = |idc, full| {
            ColorDescription {
                color_description_idc: idc,
                primaries: None,
                full_range_flag: full,
            }
            .derived()
        };
        let explicit_cd = |t, full| {
            ColorDescription {
                color_description_idc: 0,
                primaries: Some(t),
                full_range_flag: full,
            }
            .derived()
        };
        assert_eq!(preset_cd(1, false), explicit_cd(triple(1, 1, 1), false));
        assert_eq!(preset_cd(1, false).code_points, triple(1, 1, 1));
        for (idc, exp) in [
            (2, triple(9, 16, 9)),
            (3, triple(9, 18, 9)),
            (4, triple(1, 13, 0)),
            (5, triple(1, 13, 5)),
        ] {
            assert_eq!(preset_cd(idc, false).code_points, exp);
        }
        assert_ne!(preset_cd(1, false), preset_cd(2, false));
        assert_eq!(preset_cd(50, true), explicit_cd(triple(2, 2, 2), true));
        assert!(
            preset_cd(50, true).full_range && preset_cd(50, true).code_points == triple(2, 2, 2)
        );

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
        assert_eq!(ar_idc(1), Some((1, 1)));
        assert_eq!(ar_idc(1), ar_ext(1, 1));
        assert_eq!(ar_idc(1), ar_ext(2, 2));
        assert_eq!(ar_idc(2), Some((12, 11)));
        assert_ne!(ar_idc(1), ar_idc(2));
        assert_eq!(ar_idc(17), None);
        assert_eq!(ar_ext(0, 1), Some((0, 0)));
        assert_eq!(ar_ext(0, 1), ar_idc(0));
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
