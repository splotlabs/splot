// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 film grain OBU syntax model (AV2 v1.0.0 § 5.14, § 5.18.10.2).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// `MAX_FILM_GRAIN`: number of film grain model slots (AV2 § 3).
pub const MAX_FILM_GRAIN: usize = 8;
pub(crate) const CHROMA_FORMAT_420: u32 = 0;
pub(crate) const CHROMA_FORMAT_400: u32 = 1;
#[cfg(test)]
const CHROMA_FORMAT_444: u32 = 2;
const CHROMA_FORMAT_422: u32 = 3;
pub_structs! {
    /// Parsed `film_grain_obu()` syntax (AV2 § 5.14).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FilmGrainObu {
        /// `fgm_update_flags`: bit `1 << slot` is set for each entry in `models`.
        pub update_flags: u8,
        /// `fgm_chroma_idc`: chroma format, with the values of `chroma_format_idc`.
        pub chroma_idc: u32,
        /// `subX`: chroma has half the horizontal resolution, or the format is monochrome.
        pub sub_x: bool,
        /// `subY`: chroma has half the vertical resolution, or the format is monochrome.
        pub sub_y: bool,
        /// The format has no chroma planes.
        pub monochrome: bool,
        /// New models in the order of their slots.
        pub models: Vec<FilmGrainSlotUpdate>,
    }
    /// One updated film grain model slot within a `film_grain_obu()` (AV2 § 5.14).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FilmGrainSlotUpdate {
        /// `fgm_id` that selects the model in a frame header, 0 to 7.
        pub slot: u8,
        /// Parameters that replace those of the slot.
        pub model: FilmGrainModel,
    }
    /// One scaling-function point: `(value, scaling)` (AV2 § 5.18.10.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct FilmGrainScalingPoint {
        /// Sample value: the sum of the signaled increments.
        pub value: u32,
        /// Strength of the grain at `value`.
        pub scaling: u32,
    }
    /// Parsed `film_grain_model()` syntax (AV2 § 5.18.10.2).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.18.10.2")]
    pub struct FilmGrainModel {
        pub chroma_scaling_from_luma: bool, pub num_y_points: u8,
        /// Points of the luma function, in the order of their values.
        pub point_y: Vec<FilmGrainScalingPoint>,
        pub num_cb_points: u8,
        /// Points of the Cb function, in the order of their values.
        pub point_cb: Vec<FilmGrainScalingPoint>,
        pub num_cr_points: u8,
        /// Points of the Cr function, in the order of their values.
        pub point_cr: Vec<FilmGrainScalingPoint>,
        pub grain_scaling_minus_8: u8, pub ar_coeff_lag: u8,
        /// Signed luma coefficients, after the subtraction of the offset.
        pub ar_coeffs_y: Vec<i32>,
        /// Signed Cb coefficients, after the subtraction of the offset.
        pub ar_coeffs_cb: Vec<i32>,
        /// Signed Cr coefficients, after the subtraction of the offset.
        pub ar_coeffs_cr: Vec<i32>,
        pub ar_coeff_shift_minus_6: u8, pub grain_scale_shift: u8, pub cb_mult: Option<u8>,
        pub cb_luma_mult: Option<u8>, pub cb_offset: Option<u16>, pub cr_mult: Option<u8>,
        pub cr_luma_mult: Option<u8>, pub cr_offset: Option<u16>, pub overlap_flag: bool,
        pub clip_to_restricted_range: bool,
        pub mc_identity: bool,
        pub film_grain_block_size: bool,
    }
}
impl FilmGrainScalingPoint {
    /// The point `(value, scaling)`.
    pub const fn new(value: u32, scaling: u32) -> Self {
        Self { value, scaling }
    }
}
pub(crate) const fn chroma_subsampling(chroma_idc: u32) -> (bool, bool) {
    match chroma_idc {
        CHROMA_FORMAT_420 | CHROMA_FORMAT_400 => (true, true),
        CHROMA_FORMAT_422 => (true, false),
        _ => (false, false),
    }
}
noop_parsers! {
    /// Parses a `film_grain_obu()` (AV2 § 5.14).
    parse_film_grain() -> FilmGrainObu => parse_film_grain_with_reader;
}
pub(crate) fn parse_film_grain_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<FilmGrainObu> {
    let mut models = Vec::new();
    let (update_flags, chroma_idc) = read_updates(sr, &mut models)?;
    let (sub_x, sub_y) = chroma_subsampling(chroma_idc);
    Ok(FilmGrainObu {
        update_flags,
        chroma_idc,
        sub_x,
        sub_y,
        monochrome: chroma_idc == CHROMA_FORMAT_400,
        models,
    })
}
/// Reads the complete OBU before the decoder publishes any slot, and returns `fgm_chroma_idc`.
///
/// # Errors
/// Returns the same errors as [`parse_film_grain`]. On error, discard `storage`.
#[doc(hidden)]
pub fn parse_film_grain_updates<'a>(
    reader: &mut BitReader<'_>,
    storage: &'a mut Vec<FilmGrainSlotUpdate>,
) -> Result<(u32, &'a mut [FilmGrainSlotUpdate])> {
    let (flags, chroma_idc) = SyntaxReader::with_noop(reader, |sr| read_updates(sr, storage))?;
    Ok((chroma_idc, &mut storage[..flags.count_ones() as usize]))
}
fn read_updates<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    models: &mut Vec<FilmGrainSlotUpdate>,
) -> Result<(u8, u32)> {
    sr.in_struct("film_grain_obu", Some("5.14"), |sr| {
        let flags = sr.read_bits_u8("fgm_update_flags", 8)?;
        let chroma_idc = sr.read_uvlc("fgm_chroma_idc")?;
        let count = flags.count_ones() as usize;
        if models.len() < count {
            models.resize_with(count, || FilmGrainSlotUpdate {
                slot: 0,
                model: FilmGrainModel::default(),
            });
        }
        for (slot, update) in (0..MAX_FILM_GRAIN)
            .filter(|s| flags & (1 << s) != 0)
            .zip(models)
        {
            update.slot = slot as u8;
            sr.in_loop_item("slot", slot, |sr| {
                parse_film_grain_model(sr, chroma_idc == CHROMA_FORMAT_400, &mut update.model)
            })?;
        }
        Ok((flags, chroma_idc))
    })
}
fn read_scaling_points<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    points: &mut Vec<FilmGrainScalingPoint>,
    count_name: &'static str,
    value_name: &'static str,
    scaling_name: &'static str,
) -> Result<u8> {
    points.clear();
    let num_points = sr.read_bits_u8(count_name, 4)?;
    if num_points == 0 {
        return Ok(0);
    }
    let bits_incr = sr.read_bits("point_value_increment_bits_minus_1", 3)? + 1;
    let bits_scal = sr.read_bits("point_scaling_bits_minus_5", 2)? + 5;
    points.reserve_exact(num_points as usize);
    let mut value = 0u32;
    for i in 0..num_points {
        let pt = sr.in_loop_item("i", usize::from(i), |sr| {
            value += sr.read_bits(value_name, bits_incr)?;
            Ok(FilmGrainScalingPoint {
                value,
                scaling: sr.read_bits(scaling_name, bits_scal)?,
            })
        })?;
        points.push(pt);
    }
    Ok(num_points)
}
fn read_ar_coeffs<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coeffs: &mut Vec<i32>,
    present: bool,
    (bits_name, coeff_name): (&'static str, &'static str),
    count: usize,
) -> Result<()> {
    coeffs.clear();
    if !present {
        return Ok(());
    }
    let bits_coef = sr.read_bits(bits_name, 2)? + 5;
    let midpoint = 1i32 << (bits_coef - 1);
    coeffs.reserve_exact(count);
    for i in 0..count {
        coeffs.push(
            sr.in_loop_item("i", i, |sr| sr.read_bits(coeff_name, bits_coef))? as i32 - midpoint,
        );
    }
    Ok(())
}
fn parse_film_grain_model<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    monochrome: bool,
    m: &mut FilmGrainModel,
) -> Result<()> {
    sr.in_struct("film_grain_model", Some("5.18.10.2"), |sr| {
        sr_flag_or!(
            sr,
            m.chroma_scaling_from_luma,
            !monochrome,
            "monochrome",
            false
        );
        m.num_y_points = read_scaling_points(
            sr,
            &mut m.point_y,
            "num_y_points",
            "point_y_value",
            "point_y_scaling",
        )?;
        if monochrome || m.chroma_scaling_from_luma {
            sr.inferred_u64s(
                "monochrome || chroma_scaling_from_luma",
                &[("num_cb_points", 0), ("num_cr_points", 0)],
            );
            m.point_cb.clear();
            m.point_cr.clear();
            (m.num_cb_points, m.num_cr_points) = (0, 0);
        } else {
            m.num_cb_points = read_scaling_points(
                sr,
                &mut m.point_cb,
                "num_cb_points",
                "point_cb_value",
                "point_cb_scaling",
            )?;
            m.num_cr_points = read_scaling_points(
                sr,
                &mut m.point_cr,
                "num_cr_points",
                "point_cr_value",
                "point_cr_scaling",
            )?;
        }
        sr_u8!(sr, m.grain_scaling_minus_8, 2);
        sr_u8!(sr, m.ar_coeff_lag, 2);
        let lag = usize::from(m.ar_coeff_lag);
        let luma = 2 * lag * (lag + 1);
        let chroma = luma + usize::from(m.num_y_points > 0);
        read_ar_coeffs(
            sr,
            &mut m.ar_coeffs_y,
            m.num_y_points > 0,
            ("bits_per_ar_coeff_y_minus_5", "ar_coeffs_y"),
            luma,
        )?;
        read_ar_coeffs(
            sr,
            &mut m.ar_coeffs_cb,
            m.chroma_scaling_from_luma || m.num_cb_points > 0,
            ("bits_per_ar_coeff_cb_minus_5", "ar_coeffs_cb"),
            chroma,
        )?;
        read_ar_coeffs(
            sr,
            &mut m.ar_coeffs_cr,
            m.chroma_scaling_from_luma || m.num_cr_points > 0,
            ("bits_per_ar_coeff_cr_minus_5", "ar_coeffs_cr"),
            chroma,
        )?;
        sr_u8!(sr, m.ar_coeff_shift_minus_6, 2);
        sr_u8!(sr, m.grain_scale_shift, 2);
        let mut read_chroma = |present, reason, names: [&'static str; 3]| -> Result<_> {
            if present {
                Ok((
                    Some(sr.read_bits_u8(names[0], 8)?),
                    Some(sr.read_bits_u8(names[1], 8)?),
                    Some(sr.read_bits(names[2], 9)? as u16),
                ))
            } else {
                sr.absents(reason, &names);
                Ok((None, None, None))
            }
        };
        (m.cb_mult, m.cb_luma_mult, m.cb_offset) = read_chroma(
            m.num_cb_points > 0,
            "num_cb_points == 0",
            ["cb_mult", "cb_luma_mult", "cb_offset"],
        )?;
        (m.cr_mult, m.cr_luma_mult, m.cr_offset) = read_chroma(
            m.num_cr_points > 0,
            "num_cr_points == 0",
            ["cr_mult", "cr_luma_mult", "cr_offset"],
        )?;
        sr_flags!(sr, m; overlap_flag, clip_to_restricted_range);
        m.mc_identity = sr.read_flag_or(
            m.clip_to_restricted_range,
            "fg_mc_identity",
            "!clip_to_restricted_range",
            false,
        )?;
        sr_flags!(sr, m; film_grain_block_size);
        Ok(())
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};
    fn minimal_model(b: &mut Bits) {
        tbits! { b; bit(0), f(0, 4), f(0, 4), f(0, 4), f(0, 2), f(0, 2), f(0, 2), f(0, 2), raw("000") }
    }
    #[test]
    fn film_grain_models_reuse_and_errors() {
        let fg = parse_bits(
            |b| {
                tbits! { b; f(1, 8), uvlc(CHROMA_FORMAT_420) }
                minimal_model(b);
            },
            parse_film_grain,
        )
        .unwrap();
        let m = &fg.models[0].model;
        assert_eq!(
            (
                fg.update_flags,
                fg.chroma_idc,
                fg.monochrome,
                fg.models.len(),
                fg.models[0].slot,
                m.num_y_points,
                m.clip_to_restricted_range,
                m.mc_identity
            ),
            (1, CHROMA_FORMAT_420, false, 1, 0, 0, false, false)
        );
        let fg = parse_bits(|b| tbits! { b; f(2, 8), uvlc(CHROMA_FORMAT_400), f(2, 4), f(0, 3), f(0, 2), f(1, 1), f(3, 5), f(1, 1), f(4, 5), f(0, 2), f(1, 2), f(0, 2), f(16, 5), f(17, 5), f(15, 5), f(16, 5), f(0, 2), f(0, 2), raw("1110") }, parse_film_grain).unwrap();
        let m = &fg.models[0].model;
        assert_eq!(
            (
                fg.monochrome,
                fg.models[0].slot,
                m.num_y_points,
                m.point_y[0].value,
                m.point_y[1].value,
                m.point_y[1].scaling,
                m.overlap_flag,
                m.clip_to_restricted_range,
                m.mc_identity
            ),
            (true, 1, 2, 1, 2, 4, true, true, true)
        );
        assert_eq!(m.ar_coeffs_y, [0, 1, -1, 0]);
        let mut storage = vec![FilmGrainSlotUpdate {
            slot: 1,
            model: FilmGrainModel {
                point_cb: vec![FilmGrainScalingPoint::new(1, 2)],
                ar_coeffs_y: vec![1],
                ar_coeffs_cb: vec![2],
                ar_coeffs_cr: vec![3],
                cb_mult: Some(5),
                cr_offset: Some(7),
                ..FilmGrainModel::default()
            },
        }];
        let bytes = bits_bytes(
            |b| tbits! { b; f(4, 8), uvlc(CHROMA_FORMAT_400), f(0, 4), f(0, 2), f(0, 2), f(0, 2), f(0, 2), raw("0000") },
        );
        assert!(parse_film_grain_updates(&mut reader_at_zero(&bytes[..2]), &mut storage).is_err());
        let (chroma_idc, updates) =
            parse_film_grain_updates(&mut reader_at_zero(&bytes), &mut storage).unwrap();
        assert_eq!(
            (chroma_idc, &*updates, updates[0].slot, &updates[0].model),
            (
                CHROMA_FORMAT_400,
                parse_film_grain(&mut reader_at_zero(&bytes))
                    .unwrap()
                    .models
                    .as_slice(),
                2,
                &FilmGrainModel::default()
            )
        );
        let fg0 = parse_bits(
            |b| tbits! { b; f(0, 8), uvlc(CHROMA_FORMAT_420) },
            parse_film_grain,
        )
        .unwrap();
        assert!(fg0.update_flags == 0 && fg0.models.is_empty());
        let fg4 = parse_bits(
            |b| {
                tbits! { b; f(1, 8), uvlc(4) }
                minimal_model(b);
            },
            parse_film_grain,
        )
        .unwrap();
        assert_eq!(
            (fg4.chroma_idc, fg4.monochrome, fg4.models.len()),
            (4, false, 1)
        );
        assert!(
            parse_bits(
                |b| tbits! { b; f(1, 8), uvlc(CHROMA_FORMAT_444), bit(0), f(5, 4) },
                parse_film_grain
            )
            .is_err()
        );
        let tail = bits_bytes(
            |b| tbits! { b; f(1, 8), uvlc(CHROMA_FORMAT_444), bit(0), f(0, 4), f(0, 4), f(0, 4), f(0, 2), f(0, 2), f(0, 2), f(0, 2), raw("11") },
        );
        assert!(parse_film_grain(&mut reader_at_zero(&tail[..tail.len() - 1])).is_err());
        assert_eq!(
            [
                CHROMA_FORMAT_420,
                CHROMA_FORMAT_400,
                CHROMA_FORMAT_444,
                CHROMA_FORMAT_422
            ]
            .map(chroma_subsampling),
            [(true, true), (true, true), (false, false), (true, false)]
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
        fn film_grain_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_film_grain(&mut reader_at_zero(&data));
        }
    }
}
