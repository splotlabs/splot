// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 film grain OBU syntax model (AV2 v1.0.0 § 5.14, § 5.18.10.2).
//!
//! [`parse_film_grain`] reads `film_grain_obu()` (§ 5.14): an 8-bit
//! `fgm_update_flags` bitmap selecting which of the `MAX_FILM_GRAIN` model slots are
//! updated, an `fgm_chroma_idc` selecting the chroma format, and one
//! [`FilmGrainModel`] (`film_grain_model()`, § 5.18.10.2) per set slot bit.
//!
//! Reserved values such as `fgm_chroma_idc > 3` are retained for validator
//! diagnostics. Field order follows the AVM oracle `read_fgm_obu` /
//! `read_film_grain_model` (`av2/decoder/obu_fgm.c`).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};

/// `MAX_FILM_GRAIN`: number of film grain model slots (AV2 v1.0.0 § 3).
pub const MAX_FILM_GRAIN: usize = 8;

/// `CHROMA_FORMAT_420` (AV2 v1.0.0 § 6.4.2, chroma format table).
pub(crate) const CHROMA_FORMAT_420: u32 = 0;
/// `CHROMA_FORMAT_400` (monochrome).
pub(crate) const CHROMA_FORMAT_400: u32 = 1;
/// `CHROMA_FORMAT_444`.
pub(crate) const CHROMA_FORMAT_444: u32 = 2;
/// `CHROMA_FORMAT_422`.
const CHROMA_FORMAT_422: u32 = 3;

/// Parsed `film_grain_obu()` syntax (AV2 v1.0.0 § 5.14).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FilmGrainObu {
    /// `fgm_update_flags` (`f(8)`): bitmap of updated model slots. `0` is a § 6.13
    /// conformance violation but is preserved for the validator.
    pub update_flags: u8,
    /// `fgm_chroma_idc` (`uvlc()`): chroma format selector. Values greater than `3`
    /// are a § 6.13 conformance violation but are preserved for the validator.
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
#[non_exhaustive]
pub struct FilmGrainSlotUpdate {
    /// Slot index `i` in `0..MAX_FILM_GRAIN` (bit `i` of `fgm_update_flags`).
    pub slot: u8,
    /// The parsed `film_grain_model()` for this slot.
    pub model: FilmGrainModel,
}

/// One scaling-function point: `(value, scaling)` (AV2 v1.0.0 § 5.18.10.2).
///
/// `value` is the cumulative point coordinate (`point_*_value`, the per-point
/// increments summed); `scaling` is `point_*_scaling`.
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

/// Parsed `film_grain_model()` syntax (AV2 v1.0.0 § 5.18.10.2); the default
/// has every field 0, empty or absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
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

/// Returns `(subX, subY)` for an `fgm_chroma_idc` (AV2 v1.0.0 § 5.14).
///
/// Out-of-range values (`> 3`, a § 6.13 conformance violation handled by the
/// validator) fall back to `(false, false)`; `subX` / `subY` are not used by
/// `film_grain_model()` itself, so the fallback only affects the preserved summary.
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
/// The defining layer ids (`obu_tlayer_id` / `obu_mlayer_id`, used for per-slot HLS
/// availability, § 6.13) come from the OBU header rather than the payload, so the
/// validator reads them from the OBU envelope instead of threading them through here.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof),
/// [`Error::InvalidUvlc`](crate::error::Error::InvalidUvlc), or
/// [`Error::BitWidthTooLarge`](crate::error::Error::BitWidthTooLarge) from
/// [`BitReader`] when the input is truncated or a descriptor is malformed.
pub fn parse_film_grain(reader: &mut BitReader<'_>) -> Result<FilmGrainObu> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_film_grain_with_reader(&mut sr)
}

/// Parses a `film_grain_obu()` (AV2 v1.0.0 § 5.14) while reporting syntax
/// fields and bit spans to `observer`.
///
/// # Errors
/// Returns descriptor or [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof)
/// errors when the input is truncated or malformed.
pub fn parse_film_grain_observed(
    reader: &mut BitReader<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<FilmGrainObu> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_film_grain_with_reader(&mut sr)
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
        let chroma_scaling_from_luma = if monochrome {
            sr.inferred_bool("chroma_scaling_from_luma", "monochrome", false);
            false
        } else {
            sr.read_flag("chroma_scaling_from_luma")?
        };

        let (num_y_points, point_y) = read_scaling_points(
            sr,
            "num_y_points",
            "point_y_value_increment",
            "point_y_scaling",
        )?;

        let (num_cb_points, point_cb, num_cr_points, point_cr) =
            if monochrome || chroma_scaling_from_luma {
                sr.inferred_u64("num_cb_points", "monochrome || chroma_scaling_from_luma", 0);
                sr.inferred_u64("num_cr_points", "monochrome || chroma_scaling_from_luma", 0);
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
            sr.absent("cb_mult", "num_cb_points == 0");
            sr.absent("cb_luma_mult", "num_cb_points == 0");
            sr.absent("cb_offset", "num_cb_points == 0");
            (None, None, None)
        };
        let (cr_mult, cr_luma_mult, cr_offset) = if num_cr_points > 0 {
            let mult = sr.read_bits_u8("cr_mult", 8)?;
            let luma_mult = sr.read_bits_u8("cr_luma_mult", 8)?;
            let offset = sr.read_bits("cr_offset", 9)? as u16;
            (Some(mult), Some(luma_mult), Some(offset))
        } else {
            sr.absent("cr_mult", "num_cr_points == 0");
            sr.absent("cr_luma_mult", "num_cr_points == 0");
            sr.absent("cr_offset", "num_cr_points == 0");
            (None, None, None)
        };

        let overlap_flag = sr.read_flag("overlap_flag")?;
        let clip_to_restricted_range = sr.read_flag("clip_to_restricted_range")?;
        let mc_identity = if clip_to_restricted_range {
            sr.read_flag("mc_identity")?
        } else {
            sr.inferred_bool("mc_identity", "!clip_to_restricted_range", false);
            false
        };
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

    /// Appends the smallest valid `film_grain_model()` for a non-monochrome,
    /// no-points configuration (no scaling points, `ar_coeff_lag == 0`).
    fn write_minimal_model(bits: &mut Bits) {
        bits.bit(0); // chroma_scaling_from_luma = 0
        bits.f(0, 4); // num_y_points = 0
        bits.f(0, 4); // num_cb_points = 0
        bits.f(0, 4); // num_cr_points = 0
        bits.f(0, 2); // grain_scaling_minus_8
        bits.f(0, 2); // ar_coeff_lag = 0 -> numPosLuma = 0; no AR coeffs read
        bits.f(0, 2); // ar_coeff_shift_minus_6
        bits.f(0, 2); // grain_scale_shift
        bits.bit(0); // overlap_flag
        bits.bit(0); // clip_to_restricted_range = 0 -> mc_identity inferred 0
        bits.bit(0); // film_grain_block_size
    }

    #[test]
    fn film_grain_single_slot_minimal_model_parses() {
        let mut bits = Bits::default();
        bits.f(0b0000_0001, 8); // fgm_update_flags: slot 0
        bits.uvlc(CHROMA_FORMAT_420);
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
        bits.f(0b0000_0010, 8); // fgm_update_flags: slot 1
        bits.uvlc(CHROMA_FORMAT_400); // monochrome
        bits.f(2, 4); // num_y_points = 2
        bits.f(0, 3); // point_value_increment_bits_minus_1 = 0 -> bitsIncr = 1
        bits.f(0, 2); // point_scaling_bits_minus_5 = 0 -> bitsScal = 5
        bits.f(1, 1); // point_y_value[0] = 1
        bits.f(3, 5); // point_y_scaling[0] = 3
        bits.f(1, 1); // point_y_value[1] increment = 1 -> cumulative 2
        bits.f(4, 5); // point_y_scaling[1] = 4
        bits.f(0, 2); // grain_scaling_minus_8
        bits.f(1, 2); // ar_coeff_lag = 1 -> numPosLuma = 2*1*2 = 4
        bits.f(0, 2); // bits_per_ar_coeff_y_minus_5 = 0 -> bitsCoef = 5, midpoint 16
        bits.f(16, 5); // ar_coeffs_y[0] = 16 - 16 = 0
        bits.f(17, 5); // ar_coeffs_y[1] = 17 - 16 = 1
        bits.f(15, 5); // ar_coeffs_y[2] = 15 - 16 = -1
        bits.f(16, 5); // ar_coeffs_y[3] = 0
        bits.f(0, 2); // ar_coeff_shift_minus_6
        bits.f(0, 2); // grain_scale_shift
        bits.bit(1); // overlap_flag
        bits.bit(1); // clip_to_restricted_range = 1 -> read mc_identity
        bits.bit(1); // mc_identity
        bits.bit(0); // film_grain_block_size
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
        bits.f(0, 8); // fgm_update_flags = 0 (a §6.13 violation, but parses)
        bits.uvlc(CHROMA_FORMAT_420);
        let data = bits.into_bytes();
        let fg = parse(&data).unwrap();
        assert_eq!(fg.update_flags, 0);
        assert!(fg.models.is_empty());
    }

    #[test]
    fn film_grain_out_of_range_chroma_idc_is_preserved() {
        let mut bits = Bits::default();
        bits.f(0b0000_0001, 8); // slot 0
        bits.uvlc(4); // fgm_chroma_idc = 4 (>3, a §6.13 violation)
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
        bits.f(0b0000_0001, 8); // slot 0
        bits.uvlc(CHROMA_FORMAT_444);
        bits.bit(0); // chroma_scaling_from_luma
        bits.f(5, 4); // num_y_points = 5, but no point payload follows -> EOF
        let data = bits.into_bytes();
        assert!(parse(&data).is_err());
    }

    #[test]
    fn truncated_film_grain_tail_flags_is_error() {
        let mut bits = Bits::default();
        bits.f(0b0000_0001, 8);
        bits.uvlc(CHROMA_FORMAT_444);
        bits.bit(0);
        bits.f(0, 4);
        bits.f(0, 4);
        bits.f(0, 4);
        bits.f(0, 2);
        bits.f(0, 2);
        bits.f(0, 2);
        bits.f(0, 2);
        bits.bit(1);
        bits.bit(1);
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
        /// The film-grain parser must never panic on arbitrary input.
        #[test]
        fn film_grain_parser_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..256),
        ) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_film_grain(&mut reader);
        }
    }
}
