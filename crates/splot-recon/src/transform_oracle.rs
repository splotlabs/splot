// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar references for the isolated transform fixtures.

use crate::{DpcmDirection, InverseTransform2d, InverseTransform2dOuter, ReconError};

pub use crate::dequant_process::{reference_cctx_pair, reference_dequantize};
pub use crate::secondary_transform::{reference_secondary_transform, secondary_scan_route};

/// Computes the outer transform for a valid fixture, using scalar 1D passes.
///
/// # Errors
/// Returns an error on invalid geometry or a long coefficient prefix.
pub fn outer(params: &InverseTransform2dOuter, coefficients: &[i32]) -> crate::Result<Vec<i32>> {
    if !(2..=6).contains(&params.log2_width)
        || !(2..=6).contains(&params.log2_height)
        || (params.lossless
            && !params.plane_tx_type_is_idtx
            && (params.log2_width != 2 || params.log2_height != 2))
    {
        return Err(ReconError::InvalidParameter {
            context: "InvalidInverseTransform2dShape",
        });
    }
    let (w, h) = (1 << params.log2_width, 1 << params.log2_height);
    let (aw, ah) = (w.min(32), h.min(32));
    if coefficients.len() > aw * ah {
        return Err(ReconError::BufferLengthMismatch {
            expected: aw * ah,
            actual: coefficients.len(),
        });
    }
    let mut adjusted = vec![0i32; aw * ah];
    if params.lossless && params.plane_tx_type_is_idtx {
        let down = 3 - u32::from(aw * ah > 256) - u32::from(aw * ah > 1024);
        for (out, &coefficient) in adjusted.iter_mut().zip(coefficients) {
            *out = coefficient >> down;
        }
    } else {
        let mut input = vec![0; aw * ah];
        for (out, &coefficient) in input.iter_mut().zip(coefficients) {
            *out = coefficient;
        }
        let inner = InverseTransform2d {
            log2_width: params.log2_width,
            log2_height: params.log2_height,
            lossless: params.lossless,
            row_type: params.row_type,
            col_type: params.col_type,
            row_shift: params.row_shift,
            col_shift: params.col_shift,
            bit_depth: params.bit_depth,
        };
        crate::inverse_transform_2d::reference_transform_2d(
            &inner,
            &input,
            &mut adjusted,
            &mut [0; 32 * 32],
        )?;
    }
    for i in 0..adjusted.len() {
        let previous = match params.dpcm {
            Some(DpcmDirection::Horizontal) if i % aw != 0 => adjusted[i - 1],
            Some(DpcmDirection::Vertical) if i >= aw => adjusted[i - aw],
            _ => 0,
        };
        adjusted[i] = adjusted[i].wrapping_add(previous);
    }
    Ok((0..w * h)
        .map(|i| adjusted[(i / w * ah / h) * aw + (i % w * aw / w)])
        .collect())
}
