// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `quantizer_matrix_obu()` writer (AV2 v1.0.0 § 5.13 / § 5.4.11, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-13`, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-11`) — the inverse of [`splot_core::headers::quantizer_matrix::parse_quantizer_matrix`].

use crate::write::guard::{WriteResult, err_qm as non_canonical};
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixObu, UserDefinedQmTransform, diagonal_scan_2d,
};
use splot_core::write::BitWriter;

const QM_BIT_MAP_BITS: u32 = 15;
const NUM_CUSTOM_QMS: u8 = 15;
const INITIAL_QM_QUANT: i32 = 32;
const QUANT_MODULUS: i32 = 256;
const QUANT_DELTA_MAX: i32 = 127;

/// Writes a `quantizer_matrix_obu()` body (AV2 v1.0.0 § 5.13), the inverse of [`splot_core::headers::quantizer_matrix::parse_quantizer_matrix`], canonicalizing to the long form (see the module docs). The OBU header and the non-extensible OBU tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_quantizer_matrix(writer: &mut BitWriter, qm: &QuantizerMatrixObu) -> WriteResult<()> {
    write_quantizer_matrix_with(writer, qm, false)
}

/// Writes a `quantizer_matrix_obu()` body (AV2 v1.0.0 § 5.13 / § 5.4.11) using the § 5.4.11 `qm_copy_from_previous_plane`, `qm_8x8_is_symmetric`, and `qm_4x8_is_transpose_of_8x4` flags whenever the plane values allow them.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
#[cold]
#[inline(never)]
pub fn write_quantizer_matrix_compact(
    writer: &mut BitWriter,
    qm: &QuantizerMatrixObu,
) -> WriteResult<()> {
    write_quantizer_matrix_with(writer, qm, true)
}

fn write_quantizer_matrix_with(
    writer: &mut BitWriter,
    qm: &QuantizerMatrixObu,
    compact: bool,
) -> WriteResult<()> {
    writer.draft_aligned(|scratch| {
        let derived_num_planes: u8 = if qm.chroma_info_present { 3 } else { 1 };
        if qm.num_planes != derived_num_planes {
            return Err(non_canonical("num_planes"));
        }
        let set_bits = (0..NUM_CUSTOM_QMS).filter(|&level| qm.qm_bit_map & (1u16 << level) != 0);
        if qm.levels.len() != set_bits.clone().count() {
            return Err(non_canonical("level_count"));
        }
        scratch.write_bits(u32::from(qm.qm_bit_map), QM_BIT_MAP_BITS)?;
        scratch.write_flag(qm.chroma_info_present)?;
        for (level, bit) in qm.levels.iter().zip(set_bits) {
            if level.level != bit {
                return Err(non_canonical("level_index"));
            }
            match (level.is_default, &level.matrices) {
                (true, None) => scratch.write_bit(1)?,
                (false, Some(matrices)) => {
                    scratch.write_bit(0)?;
                    write_user_defined_qm_level(scratch, matrices, qm.num_planes, compact)?;
                }
                _ => return Err(non_canonical("is_default_gate")),
            }
        }
        Ok(())
    })
}

fn write_user_defined_qm_level(
    scratch: &mut BitWriter,
    matrices: &[UserDefinedQmTransform],
    num_planes: u8,
    compact: bool,
) -> WriteResult<()> {
    if matrices.len() != FundamentalQmTransform::ALL.len() {
        return Err(non_canonical("transform_count"));
    }
    for (t, matrix) in matrices.iter().enumerate() {
        if matrix.transform != FundamentalQmTransform::ALL[t] {
            return Err(non_canonical("transform_order"));
        }
        if matrix.planes.len() != usize::from(num_planes) {
            return Err(non_canonical("plane_count"));
        }
        for plane_idx in 0..matrix.planes.len() {
            write_user_defined_qm_plane(scratch, matrices, t, plane_idx, compact)?;
        }
    }
    Ok(())
}

fn write_user_defined_qm_plane(
    scratch: &mut BitWriter,
    matrices: &[UserDefinedQmTransform],
    t: usize,
    plane_idx: usize,
    compact: bool,
) -> WriteResult<()> {
    let plane = &matrices[t].planes[plane_idx];
    let (width, height) = FundamentalQmTransform::ALL[t].dimensions();
    if plane.width != width || plane.height != height {
        return Err(non_canonical("plane_dimensions"));
    }
    let (w, h) = (usize::from(width), usize::from(height));
    if plane.values.len() != w * h {
        return Err(non_canonical("plane_value_count"));
    }
    if plane.values.contains(&0) {
        return Err(non_canonical("coefficient_zero"));
    }
    if plane_idx > 0 {
        let copy = compact && plane.values == matrices[t].planes[plane_idx - 1].values;
        scratch.write_flag(copy)?;
        if copy {
            return Ok(());
        }
    }
    let mut symmetric = false;
    if t == 0 {
        symmetric = compact && is_symmetric_8x8(&plane.values);
        scratch.write_flag(symmetric)?;
    } else if t == 2 {
        let transpose = compact
            && is_transpose_4x8_of_8x4(&plane.values, &matrices[1].planes[plane_idx].values);
        scratch.write_flag(transpose)?;
        if transpose {
            return Ok(());
        }
    }
    let scan = diagonal_scan_2d(w, h);
    let mut quant = INITIAL_QM_QUANT;
    for (idx, &pos) in scan.iter().enumerate() {
        let row = pos / w;
        let col = pos % w;
        if t == 0 && symmetric && col > row {
            quant = i32::from(plane.values[col * w + row]);
            continue;
        }
        if compact
            && scan[idx..]
                .iter()
                .all(|&p| i32::from(plane.values[p]) == quant)
        {
            let repeat_delta = if quant <= 128 {
                -quant
            } else {
                QUANT_MODULUS - quant
            };
            let remaining_coded = scan[idx..]
                .iter()
                .filter(|&&p| !(t == 0 && symmetric && (p % w) > (p / w)))
                .count();
            if svlc_bits(repeat_delta) < remaining_coded {
                scratch.write_svlc(repeat_delta)?;
                return Ok(());
            }
        }
        let target = i32::from(plane.values[pos]);
        scratch.write_svlc(quant_delta_for(quant, target))?;
        quant = target;
    }
    Ok(())
}

fn svlc_bits(value: i32) -> usize {
    let u = if value > 0 {
        2 * i64::from(value) - 1
    } else {
        -2 * i64::from(value)
    };
    2 * usize::try_from((u as u64 + 1).ilog2()).unwrap_or(0) + 1
}

fn is_symmetric_8x8(values: &[u8]) -> bool {
    (0..8).all(|r| ((r + 1)..8).all(|c| values[r * 8 + c] == values[c * 8 + r]))
}

fn is_transpose_4x8_of_8x4(tx4x8: &[u8], tx8x4: &[u8]) -> bool {
    (0..8).all(|row| (0..4).all(|col| tx4x8[row * 4 + col] == tx8x4[col * 8 + row]))
}

fn quant_delta_for(quant: i32, target: i32) -> i32 {
    let raw = (target - quant).rem_euclid(QUANT_MODULUS);
    if raw > QUANT_DELTA_MAX {
        raw - QUANT_MODULUS
    } else {
        raw
    }
}

#[cfg(test)]
#[path = "quantizer_matrix_tests.rs"]
mod tests;
