// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

/// Scalar class for a padded PC-Wiener input block.
///
/// # Errors
/// Returns an error when the quantizer offsets cannot be derived.
#[expect(clippy::too_many_arguments)]
pub fn pc_wiener_classify_cell_scalar<T: ReconSample>(
    rows: &[&[T]],
    origin: isize,
    params: &PcWienerClassifyParams,
    cx: isize,
    cy: isize,
    skip_grid: &[u8],
    skip_w: usize,
    subclasses: &[u8; PC_WIENER_LUT_CLASSES],
) -> Result<u8> {
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y - origin) as usize][(x - origin) as usize].to_u16())
    };
    let mut f = [0i32; PC_WIENER_NUM_FEATURES];
    for dy in -1..5isize {
        for dx in -1..5isize {
            let fx = (cx + dx).min(params.block_end_x as isize + 2);
            let fy = cy + dy;
            let c = at(fx, fy);
            f[1] += (at(fx, fy - 1) + at(fx, fy + 1) - 2 * c).abs();
            f[2] += (at(fx + 1, fy - 1) + at(fx - 1, fy + 1) - 2 * c).abs();
            f[3] += (at(fx - 1, fy - 1) + at(fx + 1, fy + 1) - 2 * c).abs();
        }
    }
    let scale_shift = u32::from(params.bit_depth.bits() - 8);
    let skip_sum = i32::from(pc_wiener_skip_sum_scalar(params, cx, cy, skip_grid, skip_w));
    let offsets = qval_tx_skip_offsets(
        params.base_q_idx,
        skip_sum * PC_WIENER_NORMALIZER[PC_WIENER_NUM_FEATURES],
        params.bit_depth,
    )?;
    let mut lut_input = 0usize;
    for i in 0..PC_WIENER_NUM_FEATURES {
        let nf = round2_i32(f[i] * PC_WIENER_NORMALIZER[i], scale_shift);
        let q = (round2_signed_i32(nf + offsets[i], PC_WIENER_PREC_FEATURE).clamp(0, 255) >> 5)
            as usize;
        lut_input += q << (9 - 3 * i);
    }
    Ok(subclasses[usize::from(PC_WIENER_LUT_TO_CLASS[lut_input])])
}

/// Scalar filter for checking PC-Wiener output samples and guards.
///
/// # Errors
/// Returns an error when the output storage cannot represent a converted sample.
pub fn pc_wiener_filter_block_scalar<T: ReconSample>(
    out: &mut [T],
    params: &PcWienerFilter<'_>,
    rows: &[&[T]],
    col_off: usize,
) -> Result<()> {
    const R: isize = PC_WIENER_FILTER_TAP_RADIUS as isize;
    let filters = &PC_WIENER_FILTERS[params.filter_set_index];
    let sub_cols = params.width.div_ceil(PC_WIENER_BLOCK_SIZE);
    let max = i32::from(params.bit_depth.max_sample());
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y + R) as usize][col_off + (x + R) as usize].to_u16())
    };
    for r in 0..params.height {
        for c in 0..params.width {
            let cls = usize::from(params.subclasses[(r / 4) * sub_cols + c / 4]);
            let coeffs = &filters[cls];
            let center = at(c as isize, r as isize);
            let mut sum = (center << PC_WIENER_PREC_BITS) + center * coeffs[12];
            for (&(dy, dx), &coeff) in PC_WIENER_CONFIG.iter().zip(coeffs) {
                sum += (at(c as isize + dx, r as isize + dy)
                    + at(c as isize - dx, r as isize - dy))
                    * coeff;
            }
            let sample = round2_i32(sum, PC_WIENER_PREC_BITS).clamp(0, max) as u16;
            out[r * params.output_stride + c] = T::try_from_u16(sample)?;
        }
    }
    Ok(())
}

/// Counts the transform-skip flags in the scalar PC-Wiener reference window.
pub fn pc_wiener_skip_sum_scalar(
    params: &PcWienerClassifyParams,
    cx: isize,
    cy: isize,
    skip_grid: &[u8],
    stride: usize,
) -> u8 {
    let block_start = ((cx as usize) >> 6) << 6;
    let block_end = (block_start + 63).min(params.block_end_x);
    let mut sum = 0;
    for dy in -1..5 {
        let sy = ((cy + dy).clamp(
            params.luma_stripe_start_y as isize,
            params.luma_stripe_end_y as isize,
        ) as usize)
            .clamp(params.tile_start_y, params.tile_end_y)
            >> 2;
        for dx in -1..5 {
            let sx = ((cx + dx).clamp(block_start as isize, block_end as isize) as usize) >> 2;
            sum += skip_grid[sy * stride + sx];
        }
    }
    sum
}
