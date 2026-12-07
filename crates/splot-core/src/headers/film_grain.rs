// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 film grain OBU syntax model (AV2 v1.0.0 § 5.14, § 5.18.10.2).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};

/// `MAX_FILM_GRAIN`: number of film grain model slots (AV2 v1.0.0 § 3).
pub const MAX_FILM_GRAIN: usize = 8;

pub(crate) const CHROMA_FORMAT_420: u32 = 0;
pub(crate) const CHROMA_FORMAT_400: u32 = 1;
pub(crate) const CHROMA_FORMAT_444: u32 = 2;
const CHROMA_FORMAT_422: u32 = 3;

/// Parsed `film_grain_obu()` syntax (AV2 v1.0.0 § 5.14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmGrainObu {
    /// `fgm_update_flags` (`f(8)`): bitmap of updated model slots.
    pub update_flags: u8,
    /// `fgm_chroma_idc` (`uvlc()`): chroma format selector.
    pub chroma_idc: u32,
    /// `subX` derived from `fgm_chroma_idc` (§ 5.14).
    pub sub_x: bool,
    /// `subY` derived from `fgm_chroma_idc` (§ 5.14).
    pub sub_y: bool,
    /// `monochrome = fgm_chroma_idc == CHROMA_FORMAT_400`.
    pub monochrome: bool,
    /// One entry per set bit of `update_flags`, in ascending slot order.
    pub models: Vec<FilmGrainSlotUpdate>,
}

/// One updated film grain model slot within a `film_grain_obu()` (AV2 v1.0.0 § 5.14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmGrainSlotUpdate {
    /// Slot index `i` in `0..MAX_FILM_GRAIN` (bit `i` of `fgm_update_flags`).
    pub slot: u8,
    /// The parsed `film_grain_model()` for this slot.
    pub model: FilmGrainModel,
}

/// One scaling-function point: `(value, scaling)` (AV2 v1.0.0 § 5.18.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FilmGrainScalingPoint {
    /// Cumulative point coordinate.
    pub value: u32,
    /// Point scaling value.
    pub scaling: u32,
}

impl FilmGrainScalingPoint {
    /// The point `(value, scaling)`.
    #[must_use]
    pub const fn new(value: u32, scaling: u32) -> Self {
        Self { value, scaling }
    }
}

/// Parsed `film_grain_model()` syntax (AV2 v1.0.0 § 5.18.10.2); the default has every field 0, empty or absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilmGrainModel {
    /// `chroma_scaling_from_luma` (`f(1)`; forced `0` when monochrome).
    pub chroma_scaling_from_luma: bool,
    /// `num_y_points` (`f(4)`).
    pub num_y_points: u8,
    /// Luma scaling-function points (`point_y_value` / `point_y_scaling`).
    pub point_y: Vec<FilmGrainScalingPoint>,
    /// `num_cb_points` (`f(4)`; `0` when monochrome or `chroma_scaling_from_luma`).
    pub num_cb_points: u8,
    /// Cb scaling-function points.
    pub point_cb: Vec<FilmGrainScalingPoint>,
    /// `num_cr_points` (`f(4)`; `0` when monochrome or `chroma_scaling_from_luma`).
    pub num_cr_points: u8,
    /// Cr scaling-function points.
    pub point_cr: Vec<FilmGrainScalingPoint>,
    /// `grain_scaling_minus_8` (`f(2)`).
    pub grain_scaling_minus_8: u8,
    /// `ar_coeff_lag` (`f(2)`).
    pub ar_coeff_lag: u8,
    /// `ar_coeffs_y[i]` (each de-biased by `1 << (bitsCoef - 1)`).
    pub ar_coeffs_y: Vec<i32>,
    /// `ar_coeffs_cb[i]`.
    pub ar_coeffs_cb: Vec<i32>,
    /// `ar_coeffs_cr[i]`.
    pub ar_coeffs_cr: Vec<i32>,
    /// `ar_coeff_shift_minus_6` (`f(2)`).
    pub ar_coeff_shift_minus_6: u8,
    /// `grain_scale_shift` (`f(2)`).
    pub grain_scale_shift: u8,
    /// `cb_mult` (`f(8)`; present when `num_cb_points > 0`).
    pub cb_mult: Option<u8>,
    /// `cb_luma_mult` (`f(8)`; present when `num_cb_points > 0`).
    pub cb_luma_mult: Option<u8>,
    /// `cb_offset` (`f(9)`; present when `num_cb_points > 0`).
    pub cb_offset: Option<u16>,
    /// `cr_mult` (`f(8)`; present when `num_cr_points > 0`).
    pub cr_mult: Option<u8>,
    /// `cr_luma_mult` (`f(8)`; present when `num_cr_points > 0`).
    pub cr_luma_mult: Option<u8>,
    /// `cr_offset` (`f(9)`; present when `num_cr_points > 0`).
    pub cr_offset: Option<u16>,
    /// `overlap_flag` (`f(1)`).
    pub overlap_flag: bool,
    /// `clip_to_restricted_range` (`f(1)`).
    pub clip_to_restricted_range: bool,
    /// `fg_mc_identity` (`f(1)`; forced `0` unless `clip_to_restricted_range`).
    pub mc_identity: bool,
    /// `film_grain_block_size` (`f(1)`).
    pub film_grain_block_size: bool,
}

pub(crate) const fn chroma_subsampling(chroma_idc: u32) -> (bool, bool) {
    #[expect(clippy::match_same_arms)]
    match chroma_idc {
        CHROMA_FORMAT_420 | CHROMA_FORMAT_400 => (true, true),
        CHROMA_FORMAT_422 => (true, false),
        CHROMA_FORMAT_444 => (false, false),
        _ => (false, false),
    }
}

/// Parses a `film_grain_obu()` (AV2 v1.0.0 § 5.14).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof), [`Error::InvalidUvlc`](crate::error::Error::InvalidUvlc), or [`Error::BitWidthTooLarge`](crate::error::Error::BitWidthTooLarge) from [`BitReader`] when the input is truncated or a descriptor is malformed.
pub fn parse_film_grain(reader: &mut BitReader<'_>) -> Result<FilmGrainObu> {
    SyntaxReader::with_noop(reader, |sr| parse_film_grain_with_reader(sr))
}

pub(crate) fn parse_film_grain_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<FilmGrainObu> {
    sr.in_struct("film_grain_obu", Some("5.14"), |sr| {
        let update_flags = sr.read_bits_u8("fgm_update_flags", 8)?;
        let chroma_idc = sr.read_uvlc("fgm_chroma_format_idc")?;
        let monochrome = chroma_idc == CHROMA_FORMAT_400;
        let (sub_x, sub_y) = chroma_subsampling(chroma_idc);
        let mut models = Vec::with_capacity(update_flags.count_ones() as usize);
        for slot in 0..MAX_FILM_GRAIN {
            if update_flags & (1 << slot) == 0 {
                continue;
            }
            let model =
                sr.in_loop_item("slot", slot, |sr| parse_film_grain_model(sr, monochrome))?;
            models.push(FilmGrainSlotUpdate {
                slot: slot as u8,
                model,
            });
        }
        Ok(FilmGrainObu {
            update_flags,
            chroma_idc,
            sub_x,
            sub_y,
            monochrome,
            models,
        })
    })
}

fn read_scaling_points<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    count_name: &'static str,
    value_name: &'static str,
    scaling_name: &'static str,
) -> Result<(u8, Vec<FilmGrainScalingPoint>)> {
    let num_points = sr.read_bits_u8(count_name, 4)?;
    if num_points == 0 {
        return Ok((0, Vec::new()));
    }
    let bits_incr = sr.read_bits("point_value_increment_bits_minus_1", 3)? + 1;
    let bits_scal = sr.read_bits("point_scaling_bits_minus_5", 2)? + 5;
    let mut points = Vec::with_capacity(num_points as usize);
    let mut value = 0u32;
    for i in 0..num_points {
        let point = sr.in_loop_item("i", usize::from(i), |sr| {
            let increment = sr.read_bits(value_name, bits_incr)?;
            value = if i == 0 { increment } else { value + increment };
            let scaling = sr.read_bits(scaling_name, bits_scal)?;
            Ok(FilmGrainScalingPoint { value, scaling })
        })?;
        points.push(point);
    }
    Ok((num_points, points))
}

fn read_ar_coeffs<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coeff_name: &'static str,
    count: usize,
) -> Result<Vec<i32>> {
    let bits_coef = sr.read_bits("bits_per_coeff_minus_5", 2)? + 5;
    let midpoint = 1i32 << (bits_coef - 1);
    let mut coeffs = Vec::with_capacity(count);
    for i in 0..count {
        let raw = sr.in_loop_item("i", i, |sr| sr.read_bits(coeff_name, bits_coef))? as i32;
        coeffs.push(raw - midpoint);
    }
    Ok(coeffs)
}

fn parse_film_grain_model<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    monochrome: bool,
) -> Result<FilmGrainModel> {
    sr.in_struct("film_grain_model", Some("5.18.10.2"), |sr| {
        let chroma_scaling_from_luma =
            sr.read_flag_or(!monochrome, "chroma_scaling_from_luma", "monochrome", false)?;
        let (num_y_points, point_y) = read_scaling_points(
            sr,
            "num_y_points",
            "point_y_value_increment",
            "point_y_scaling",
        )?;
        let (num_cb_points, point_cb, num_cr_points, point_cr) =
            if monochrome || chroma_scaling_from_luma {
                sr.inferred_u64s(
                    "monochrome || chroma_scaling_from_luma",
                    &[("num_cb_points", 0), ("num_cr_points", 0)],
                );
                (0, Vec::new(), 0, Vec::new())
            } else {
                let (num_cb, cb) = read_scaling_points(
                    sr,
                    "num_cb_points",
                    "point_cb_value_increment",
                    "point_cb_scaling",
                )?;
                let (num_cr, cr) = read_scaling_points(
                    sr,
                    "num_cr_points",
                    "point_cr_value_increment",
                    "point_cr_scaling",
                )?;
                (num_cb, cb, num_cr, cr)
            };
        let grain_scaling_minus_8 = sr.read_bits_u8("grain_scaling_minus_8", 2)?;
        let ar_coeff_lag = sr.read_bits_u8("ar_coeff_lag", 2)?;
        let num_pos_luma = 2 * (ar_coeff_lag as usize) * (ar_coeff_lag as usize + 1);
        let mut num_pos_chroma = num_pos_luma;
        let ar_coeffs_y = if num_y_points > 0 {
            num_pos_chroma = num_pos_luma + 1;
            read_ar_coeffs(sr, "ar_coeffs_y_plus_128", num_pos_luma)?
        } else {
            Vec::new()
        };
        let ar_coeffs_cb = if chroma_scaling_from_luma || num_cb_points > 0 {
            read_ar_coeffs(sr, "ar_coeffs_cb_plus_128", num_pos_chroma)?
        } else {
            Vec::new()
        };
        let ar_coeffs_cr = if chroma_scaling_from_luma || num_cr_points > 0 {
            read_ar_coeffs(sr, "ar_coeffs_cr_plus_128", num_pos_chroma)?
        } else {
            Vec::new()
        };
        let ar_coeff_shift_minus_6 = sr.read_bits_u8("ar_coeff_shift_minus_6", 2)?;
        let grain_scale_shift = sr.read_bits_u8("grain_scale_shift", 2)?;
        let (cb_mult, cb_luma_mult, cb_offset) = if num_cb_points > 0 {
            let mult = sr.read_bits_u8("cb_mult", 8)?;
            let luma_mult = sr.read_bits_u8("cb_luma_mult", 8)?;
            let offset = sr.read_bits("cb_offset", 9)? as u16;
            (Some(mult), Some(luma_mult), Some(offset))
        } else {
            sr.absents(
                "num_cb_points == 0",
                &["cb_mult", "cb_luma_mult", "cb_offset"],
            );
            (None, None, None)
        };
        let (cr_mult, cr_luma_mult, cr_offset) = if num_cr_points > 0 {
            let mult = sr.read_bits_u8("cr_mult", 8)?;
            let luma_mult = sr.read_bits_u8("cr_luma_mult", 8)?;
            let offset = sr.read_bits("cr_offset", 9)? as u16;
            (Some(mult), Some(luma_mult), Some(offset))
        } else {
            sr.absents(
                "num_cr_points == 0",
                &["cr_mult", "cr_luma_mult", "cr_offset"],
            );
            (None, None, None)
        };
        let overlap_flag = sr.read_flag("overlap_flag")?;
        let clip_to_restricted_range = sr.read_flag("clip_to_restricted_range")?;
        let mc_identity = sr.read_flag_or(
            clip_to_restricted_range,
            "mc_identity",
            "!clip_to_restricted_range",
            false,
        )?;
        let film_grain_block_size = sr.read_flag("film_grain_block_size")?;
        Ok(FilmGrainModel {
            chroma_scaling_from_luma,
            num_y_points,
            point_y,
            num_cb_points,
            point_cb,
            num_cr_points,
            point_cr,
            grain_scaling_minus_8,
            ar_coeff_lag,
            ar_coeffs_y,
            ar_coeffs_cb,
            ar_coeffs_cr,
            ar_coeff_shift_minus_6,
            grain_scale_shift,
            cb_mult,
            cb_luma_mult,
            cb_offset,
            cr_mult,
            cr_luma_mult,
            cr_offset,
            overlap_flag,
            clip_to_restricted_range,
            mc_identity,
            film_grain_block_size,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    fn parse(bytes: &[u8]) -> Result<FilmGrainObu> {
        let mut reader = BitReader::new(bytes, ByteOffset::new(0));
        parse_film_grain(&mut reader)
    }
    fn write_minimal_model(bits: &mut Bits) {
        crate::test_bits::tbits! { bits; bit(0), f(0, 4), f(0, 4), f(0, 4), f(0, 2), f(0, 2) }
        crate::test_bits::tbits! { bits; f(0, 2), f(0, 2), raw("000") }
    }
    #[test]
    fn film_grain_single_slot_minimal_model_parses() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0b0000_0001, 8), uvlc(CHROMA_FORMAT_420) }
        write_minimal_model(&mut bits);
        let data = bits.into_bytes();
        let fg = parse(&data).unwrap();
        assert_eq!(fg.update_flags, 1);
        assert_eq!(fg.chroma_idc, CHROMA_FORMAT_420);
        assert!(!fg.monochrome);
        assert_eq!(fg.models.len(), 1);
        assert_eq!(fg.models[0].slot, 0);
        let model = &fg.models[0].model;
        assert_eq!(model.num_y_points, 0);
        assert!(!model.clip_to_restricted_range);
        assert!(!model.mc_identity);
    }
    #[test]
    fn film_grain_with_luma_points_and_ar_coeffs_parses() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0b0000_0010, 8), uvlc(CHROMA_FORMAT_400), f(2, 4) }
        crate::test_bits::tbits! { bits; f(0, 3), f(0, 2), f(1, 1), f(3, 5), f(1, 1), f(4, 5) }
        crate::test_bits::tbits! { bits; f(0, 2), f(1, 2), f(0, 2), f(16, 5), f(17, 5) }
        crate::test_bits::tbits! { bits; f(15, 5), f(16, 5), f(0, 2), f(0, 2), raw("1110") }
        let data = bits.into_bytes();
        let fg = parse(&data).unwrap();
        assert!(fg.monochrome);
        assert_eq!(fg.models[0].slot, 1);
        let model = &fg.models[0].model;
        assert_eq!(model.num_y_points, 2);
        assert_eq!(model.point_y[0].value, 1);
        assert_eq!(model.point_y[1].value, 2); // cumulative
        assert_eq!(model.point_y[1].scaling, 4);
        assert_eq!(model.ar_coeffs_y, vec![0, 1, -1, 0]);
        assert!(model.overlap_flag);
        assert!(model.clip_to_restricted_range);
        assert!(model.mc_identity);
    }
    #[test]
    fn film_grain_zero_update_flags_parses_with_no_models() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0, 8), uvlc(CHROMA_FORMAT_420) }
        let data = bits.into_bytes();
        let fg = parse(&data).unwrap();
        assert_eq!(fg.update_flags, 0);
        assert!(fg.models.is_empty());
    }
    #[test]
    fn film_grain_out_of_range_chroma_idc_is_preserved() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0b0000_0001, 8), uvlc(4) }
        write_minimal_model(&mut bits); // not monochrome (4 != 1)
        let data = bits.into_bytes();
        let fg = parse(&data).unwrap();
        assert_eq!(fg.chroma_idc, 4);
        assert!(!fg.monochrome);
        assert_eq!(fg.models.len(), 1);
    }
    #[test]
    fn truncated_film_grain_is_error_not_panic() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0b0000_0001, 8), uvlc(CHROMA_FORMAT_444), bit(0) }
        bits.f(5, 4);
        let data = bits.into_bytes();
        assert!(parse(&data).is_err());
    }
    #[test]
    fn truncated_film_grain_tail_flags_is_error() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; f(0b0000_0001, 8), uvlc(CHROMA_FORMAT_444), bit(0) }
        crate::test_bits::tbits! { bits; f(0, 4), f(0, 4), f(0, 4), f(0, 2), f(0, 2), f(0, 2) }
        crate::test_bits::tbits! { bits; f(0, 2), raw("11") }
        let bytes = bits.into_bytes();
        assert!(parse(&bytes[..bytes.len() - 1]).is_err());
    }
    #[test]
    fn chroma_subsampling_table_matches_spec() {
        assert_eq!(chroma_subsampling(CHROMA_FORMAT_420), (true, true));
        assert_eq!(chroma_subsampling(CHROMA_FORMAT_400), (true, true));
        assert_eq!(chroma_subsampling(CHROMA_FORMAT_444), (false, false));
        assert_eq!(chroma_subsampling(CHROMA_FORMAT_422), (true, false));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::span::ByteOffset;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn film_grain_parser_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..256),
        ) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_film_grain(&mut reader);
        }
    }
}
