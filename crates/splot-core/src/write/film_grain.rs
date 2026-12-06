// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `film_grain_obu()` writer (AV2 v1.0.0 § 5.14,
//! `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-14`, and the `film_grain_model()`
//! syntax § 5.18.10.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-10-2`) — the
//! inverse of [`crate::headers::film_grain::parse_film_grain`].

use crate::headers::film_grain::{
    CHROMA_FORMAT_400, FilmGrainModel, FilmGrainObu, FilmGrainScalingPoint, MAX_FILM_GRAIN,
    chroma_subsampling,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const UPDATE_FLAGS_BITS: u32 = 8;
const NUM_POINTS_BITS: u32 = 4;
const POINT_INCR_BITS_MINUS_1_BITS: u32 = 3;
const F2: u32 = 2;
const MULT_BITS: u32 = 8;
const OFFSET_BITS: u32 = 9;

const INCR_WIDTH_MIN: u32 = 1;
const INCR_WIDTH_MAX: u32 = 8;
const SCAL_WIDTH_MIN: u32 = 5;
const SCAL_WIDTH_MAX: u32 = 8;
const COEF_WIDTH_MIN: u32 = 5;
const COEF_WIDTH_MAX: u32 = 8;

/// Writes a `film_grain_obu()` body (AV2 v1.0.0 § 5.14), the inverse of
/// [`crate::headers::film_grain::parse_film_grain`]. The OBU header and the
/// `trailing_bits()` tail are the dispatch's job ([`crate::write::write_complete_obu`]);
/// this writes the typed body only.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_film_grain(writer: &mut BitWriter, fg: &FilmGrainObu) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }

    let (sub_x, sub_y) = chroma_subsampling(fg.chroma_idc);
    let monochrome = fg.chroma_idc == CHROMA_FORMAT_400;
    if fg.sub_x != sub_x || fg.sub_y != sub_y || fg.monochrome != monochrome {
        return Err(non_canonical("chroma_subsampling"));
    }

    if fg.models.len() != fg.update_flags.count_ones() as usize {
        return Err(non_canonical("slot_update_flags"));
    }

    let mut scratch = BitWriter::new();
    scratch.write_bits_u8(fg.update_flags, UPDATE_FLAGS_BITS)?;
    scratch.write_uvlc(fg.chroma_idc)?;
    let expected_slots = (0..MAX_FILM_GRAIN)
        .filter(|&slot| fg.update_flags & (1u8 << slot) != 0)
        .map(|slot| slot as u8);
    for (update, expected_slot) in fg.models.iter().zip(expected_slots) {
        if update.slot != expected_slot {
            return Err(non_canonical("slot_update_flags"));
        }
        write_film_grain_model(&mut scratch, &update.model, monochrome)?;
    }

    writer.append(&scratch)
}

fn write_film_grain_model(
    scratch: &mut BitWriter,
    model: &FilmGrainModel,
    monochrome: bool,
) -> WriteResult<()> {
    if monochrome {
        if model.chroma_scaling_from_luma {
            return Err(non_canonical("monochrome_chroma_scaling"));
        }
    } else {
        scratch.write_flag(model.chroma_scaling_from_luma)?;
    }

    if usize::from(model.num_y_points) != model.point_y.len() {
        return Err(non_canonical("num_y_points_len"));
    }
    scratch.write_bits_u8(model.num_y_points, NUM_POINTS_BITS)?;
    write_scaling_points(scratch, &model.point_y)?;

    let chroma_points_coded = !monochrome && !model.chroma_scaling_from_luma;
    if chroma_points_coded {
        if usize::from(model.num_cb_points) != model.point_cb.len() {
            return Err(non_canonical("num_cb_points_len"));
        }
        scratch.write_bits_u8(model.num_cb_points, NUM_POINTS_BITS)?;
        write_scaling_points(scratch, &model.point_cb)?;

        if usize::from(model.num_cr_points) != model.point_cr.len() {
            return Err(non_canonical("num_cr_points_len"));
        }
        scratch.write_bits_u8(model.num_cr_points, NUM_POINTS_BITS)?;
        write_scaling_points(scratch, &model.point_cr)?;
    } else if model.num_cb_points != 0
        || model.num_cr_points != 0
        || !model.point_cb.is_empty()
        || !model.point_cr.is_empty()
    {
        return Err(non_canonical("chroma_points_gate"));
    }

    scratch.write_bits_u8(model.grain_scaling_minus_8, F2)?;
    scratch.write_bits_u8(model.ar_coeff_lag, F2)?;
    let num_pos_luma = 2 * usize::from(model.ar_coeff_lag) * (usize::from(model.ar_coeff_lag) + 1);

    let (num_pos_chroma, code_y) = if model.num_y_points > 0 {
        (num_pos_luma + 1, true)
    } else {
        (num_pos_luma, false)
    };
    let expected_y_len = if code_y { num_pos_luma } else { 0 };
    if model.ar_coeffs_y.len() != expected_y_len {
        return Err(non_canonical("ar_coeffs_y_len"));
    }
    if code_y {
        write_ar_coeffs(scratch, &model.ar_coeffs_y)?;
    }

    let code_cb = model.chroma_scaling_from_luma || model.num_cb_points > 0;
    let expected_cb_len = if code_cb { num_pos_chroma } else { 0 };
    if model.ar_coeffs_cb.len() != expected_cb_len {
        return Err(non_canonical("ar_coeffs_cb_len"));
    }
    if code_cb {
        write_ar_coeffs(scratch, &model.ar_coeffs_cb)?;
    }

    let code_cr = model.chroma_scaling_from_luma || model.num_cr_points > 0;
    let expected_cr_len = if code_cr { num_pos_chroma } else { 0 };
    if model.ar_coeffs_cr.len() != expected_cr_len {
        return Err(non_canonical("ar_coeffs_cr_len"));
    }
    if code_cr {
        write_ar_coeffs(scratch, &model.ar_coeffs_cr)?;
    }

    scratch.write_bits_u8(model.ar_coeff_shift_minus_6, F2)?;
    scratch.write_bits_u8(model.grain_scale_shift, F2)?;

    write_mult_offset(
        scratch,
        model.num_cb_points > 0,
        model.cb_mult,
        model.cb_luma_mult,
        model.cb_offset,
        ("cb_mult_gate", "cb_offset_gate"),
    )?;
    write_mult_offset(
        scratch,
        model.num_cr_points > 0,
        model.cr_mult,
        model.cr_luma_mult,
        model.cr_offset,
        ("cr_mult_gate", "cr_offset_gate"),
    )?;

    scratch.write_flag(model.overlap_flag)?;
    scratch.write_flag(model.clip_to_restricted_range)?;
    if model.clip_to_restricted_range {
        scratch.write_flag(model.mc_identity)?;
    } else if model.mc_identity {
        return Err(non_canonical("mc_identity_clip"));
    }
    scratch.write_flag(model.film_grain_block_size)?;
    Ok(())
}

fn write_scaling_points(
    scratch: &mut BitWriter,
    points: &[FilmGrainScalingPoint],
) -> WriteResult<()> {
    if points.is_empty() {
        return Ok(());
    }

    let mut prev = 0u32;
    let mut max_increment = 0u32;
    let mut max_scaling = 0u32;
    for point in points {
        let increment = point
            .value
            .checked_sub(prev)
            .ok_or_else(|| non_canonical("non_monotonic_points"))?;
        max_increment = max_increment.max(increment);
        max_scaling = max_scaling.max(point.scaling);
        prev = point.value;
    }

    let bits_incr = minimal_width(max_increment, INCR_WIDTH_MIN, INCR_WIDTH_MAX)
        .ok_or_else(|| non_canonical("point_increment_width"))?;
    let bits_scal = minimal_width(max_scaling, SCAL_WIDTH_MIN, SCAL_WIDTH_MAX)
        .ok_or_else(|| non_canonical("point_scaling_width"))?;

    scratch.write_bits(bits_incr - 1, POINT_INCR_BITS_MINUS_1_BITS)?;
    scratch.write_bits(bits_scal - 5, F2)?;
    let mut prev = 0u32;
    for point in points {
        scratch.write_bits(point.value - prev, bits_incr)?;
        scratch.write_bits(point.scaling, bits_scal)?;
        prev = point.value;
    }
    Ok(())
}

fn write_ar_coeffs(scratch: &mut BitWriter, coeffs: &[i32]) -> WriteResult<()> {
    let bits_coef = minimal_coeff_width(coeffs).ok_or_else(|| non_canonical("ar_coeff_width"))?;
    scratch.write_bits(bits_coef - 5, F2)?;
    let midpoint = 1i64 << (bits_coef - 1);
    for &coeff in coeffs {
        let raw = (i64::from(coeff) + midpoint) as u32;
        scratch.write_bits(raw, bits_coef)?;
    }
    Ok(())
}

fn write_mult_offset(
    scratch: &mut BitWriter,
    present: bool,
    mult: Option<u8>,
    luma_mult: Option<u8>,
    offset: Option<u16>,
    labels: (&'static str, &'static str),
) -> WriteResult<()> {
    let (mult_gate, offset_gate) = labels;
    if present {
        let mult = mult.ok_or_else(|| non_canonical(mult_gate))?;
        let luma_mult = luma_mult.ok_or_else(|| non_canonical(mult_gate))?;
        let offset = offset.ok_or_else(|| non_canonical(offset_gate))?;
        scratch.write_bits_u8(mult, MULT_BITS)?;
        scratch.write_bits_u8(luma_mult, MULT_BITS)?;
        scratch.write_bits(u32::from(offset), OFFSET_BITS)?;
    } else {
        if mult.is_some() || luma_mult.is_some() {
            return Err(non_canonical(mult_gate));
        }
        if offset.is_some() {
            return Err(non_canonical(offset_gate));
        }
    }
    Ok(())
}

fn minimal_width(value: u32, min_width: u32, max_width: u32) -> Option<u32> {
    (min_width..=max_width).find(|&w| u64::from(value) < (1u64 << w))
}

fn minimal_coeff_width(coeffs: &[i32]) -> Option<u32> {
    (COEF_WIDTH_MIN..=COEF_WIDTH_MAX).find(|&w| {
        let half = 1i64 << (w - 1);
        coeffs
            .iter()
            .all(|&c| i64::from(c) >= -half && i64::from(c) < half)
    })
}

fn non_canonical(what: &'static str) -> WriteError {
    WriteError::NonCanonicalFilmGrain { what }
}

#[cfg(test)]
include!("film_grain_tests.rs");
