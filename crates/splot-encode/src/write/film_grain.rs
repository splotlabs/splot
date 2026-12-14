// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `film_grain_obu()` writer (AV2 v1.0.0 § 5.14, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-14`, and the `film_grain_model()` syntax § 5.18.10.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-10-2`) — the inverse of [`splot_core::headers::film_grain::parse_film_grain`].

use splot_core::headers::film_grain::{
    FilmGrainModel, FilmGrainObu, FilmGrainScalingPoint, MAX_FILM_GRAIN,
};

const CHROMA_FORMAT_420: u32 = 0;
const CHROMA_FORMAT_400: u32 = 1;
#[cfg(test)]
const CHROMA_FORMAT_444: u32 = 2;
const CHROMA_FORMAT_422: u32 = 3;

const fn chroma_subsampling(chroma_idc: u32) -> (bool, bool) {
    match chroma_idc {
        CHROMA_FORMAT_420 | CHROMA_FORMAT_400 => (true, true),
        CHROMA_FORMAT_422 => (true, false),
        _ => (false, false),
    }
}
#[cfg(test)]
use crate::write::guard::WriteError;
use crate::write::guard::{WriteResult, err_fg as non_canonical, reject_fg};
use splot_core::write::BitWriter;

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

/// Writes a `film_grain_obu()` body (AV2 v1.0.0 § 5.14), the inverse of [`splot_core::headers::film_grain::parse_film_grain`]. The OBU header and the `trailing_bits()` tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_film_grain(writer: &mut BitWriter, fg: &FilmGrainObu) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        let (sub_x, sub_y) = chroma_subsampling(fg.chroma_idc);
        let monochrome = fg.chroma_idc == CHROMA_FORMAT_400;
        reject_fg(
            fg.sub_x != sub_x || fg.sub_y != sub_y || fg.monochrome != monochrome,
            "chroma_subsampling",
        )?;
        reject_fg(
            fg.models.len() != fg.update_flags.count_ones() as usize,
            "slot_update_flags",
        )?;
        writer.write_bits_u8(fg.update_flags, UPDATE_FLAGS_BITS)?;
        writer.write_uvlc(fg.chroma_idc)?;
        let expected_slots = (0..MAX_FILM_GRAIN)
            .filter(|&slot| fg.update_flags & (1u8 << slot) != 0)
            .map(|slot| slot as u8);
        for (update, expected_slot) in fg.models.iter().zip(expected_slots) {
            reject_fg(update.slot != expected_slot, "slot_update_flags")?;
            write_film_grain_model(writer, &update.model, monochrome)?;
        }
        Ok(())
    })
}

fn write_counted_points(
    scratch: &mut BitWriter,
    count: u8,
    points: &[FilmGrainScalingPoint],
    what: &'static str,
) -> WriteResult<()> {
    reject_fg(usize::from(count) != points.len(), what)?;
    scratch.write_bits_u8(count, NUM_POINTS_BITS)?;
    write_scaling_points(scratch, points)
}

fn write_opt_ar_coeffs(
    scratch: &mut BitWriter,
    coded: bool,
    expected_len: usize,
    coeffs: &[i32],
    what: &'static str,
) -> WriteResult<()> {
    reject_fg(coeffs.len() != if coded { expected_len } else { 0 }, what)?;
    if coded {
        write_ar_coeffs(scratch, coeffs)?;
    }
    Ok(())
}

fn write_film_grain_model(
    scratch: &mut BitWriter,
    model: &FilmGrainModel,
    monochrome: bool,
) -> WriteResult<()> {
    if monochrome {
        reject_fg(model.chroma_scaling_from_luma, "monochrome_chroma_scaling")?;
    } else {
        scratch.write_flag(model.chroma_scaling_from_luma)?;
    }
    write_counted_points(
        scratch,
        model.num_y_points,
        &model.point_y,
        "num_y_points_len",
    )?;
    if !monochrome && !model.chroma_scaling_from_luma {
        write_counted_points(
            scratch,
            model.num_cb_points,
            &model.point_cb,
            "num_cb_points_len",
        )?;
        write_counted_points(
            scratch,
            model.num_cr_points,
            &model.point_cr,
            "num_cr_points_len",
        )?;
    } else {
        reject_fg(
            model.num_cb_points != 0
                || model.num_cr_points != 0
                || !model.point_cb.is_empty()
                || !model.point_cr.is_empty(),
            "chroma_points_gate",
        )?;
    }
    scratch.write_bits_u8(model.grain_scaling_minus_8, F2)?;
    scratch.write_bits_u8(model.ar_coeff_lag, F2)?;
    let num_pos_luma = 2 * usize::from(model.ar_coeff_lag) * (usize::from(model.ar_coeff_lag) + 1);
    let code_y = model.num_y_points > 0;
    let num_pos_chroma = num_pos_luma + usize::from(code_y);
    write_opt_ar_coeffs(
        scratch,
        code_y,
        num_pos_luma,
        &model.ar_coeffs_y,
        "ar_coeffs_y_len",
    )?;
    write_opt_ar_coeffs(
        scratch,
        model.chroma_scaling_from_luma || model.num_cb_points > 0,
        num_pos_chroma,
        &model.ar_coeffs_cb,
        "ar_coeffs_cb_len",
    )?;
    write_opt_ar_coeffs(
        scratch,
        model.chroma_scaling_from_luma || model.num_cr_points > 0,
        num_pos_chroma,
        &model.ar_coeffs_cr,
        "ar_coeffs_cr_len",
    )?;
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
    } else {
        reject_fg(model.mc_identity, "mc_identity_clip")?;
    }
    scratch.write_flag(model.film_grain_block_size)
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

#[cfg(test)]
#[path = "film_grain_tests.rs"]
mod film_grain_tests;
