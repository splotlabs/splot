// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Independent AV2 § 7.20.4 scalar oracle for PC-Wiener classification and filtering.

use crate::math::{round2_i32, round2_signed_i32};
use crate::{
    BitDepth, PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PC_WIENER_LUT_CLASSES,
    PcWienerClassifyParams, PcWienerFilter, PcWienerTxSkipRun, ReconSample, quantizer_value,
};
use splot_tables::tables::loop_restoration::{PC_WIENER_FILTERS, PC_WIENER_LUT_TO_CLASS};

const NUM_FEATURES: usize = 4;
const BLOCK_SIZE: usize = 4;
const PREC_FEATURE: u32 = 14;
const QUANT_TABLE_BITS: u32 = 3;
const PREC_BITS: u32 = 7;
const NORMALIZER: [i32; NUM_FEATURES + 1] = [0, 3739, 3273, 3074, 7];
const TAPS: [(isize, isize); 12] = [
    (1, 0),
    (0, 1),
    (2, 0),
    (0, 2),
    (1, 1),
    (-1, 1),
    (2, 1),
    (2, -1),
    (1, 2),
    (1, -2),
    (3, 0),
    (0, 3),
];
const MODE_WEIGHTS: [[i32; 3]; NUM_FEATURES] = [
    [-527, 15325, 321],
    [26436, -17705, 17905],
    [366, -147, -194],
    [202, -267, -179],
];
const MODE_OFFSETS: [i32; NUM_FEATURES] = [-547, -21565, -573, -680];

pub(crate) fn classify_params(
    w: usize,
    h: usize,
    bit_depth: BitDepth,
    base_q_idx: u32,
) -> PcWienerClassifyParams {
    PcWienerClassifyParams {
        x: 0,
        y: 0,
        bit_depth,
        base_q_idx,
        block_start_x: 0,
        block_end_x: w + 8,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: h + 8,
        tile_start_y: 0,
        tile_end_y: h + 8,
    }
}

pub(crate) fn skip_run(grid: &[u8], stride: usize, run: PcWienerTxSkipRun) -> &[u8] {
    let start = run.row * stride + run.col;
    &grid[start..start + run.len]
}

pub(crate) fn scalar_skip_sum(
    params: &PcWienerClassifyParams,
    [cx, cy]: [isize; 2],
    skip_grid: &[u8],
    skip_w: usize,
) -> u8 {
    let blk_x0 = ((cx as usize) >> 6) << 6;
    let blk_x1 = (blk_x0 + 63).min(params.block_end_x);
    let mut sum = 0;
    for dy in -1..5 {
        let sy = ((cy + dy).clamp(
            params.luma_stripe_start_y as isize,
            params.luma_stripe_end_y as isize,
        ) as usize)
            .clamp(params.tile_start_y, params.tile_end_y)
            >> 2;
        for dx in -1..5 {
            let sx = ((cx + dx).clamp(blk_x0 as isize, blk_x1 as isize) as usize) >> 2;
            sum += skip_grid[sy * skip_w + sx];
        }
    }
    sum
}

fn scalar_qval_tx_skip_offsets(
    qindex: u32,
    tx_skip: i32,
    bit_depth: BitDepth,
) -> [i32; NUM_FEATURES] {
    let qstep_shift = QUANT_TABLE_BITS + 10;
    let qstep = round2_i32(
        i32::try_from(quantizer_value(qindex, 0, bit_depth)).unwrap(),
        u32::from(bit_depth.bits() - 8),
    );
    let prod = round2_i32(tx_skip * qstep, 8);
    let shifted = tx_skip << (qstep_shift - 8);
    core::array::from_fn(|i| {
        let [w0, w1, w2] = MODE_WEIGHTS[i];
        let qval = w0 * shifted + w1 * qstep + w2 * prod;
        (MODE_OFFSETS[i] + round2_signed_i32(qval, qstep_shift)) * 255
    })
}

#[expect(clippy::too_many_arguments, reason = "the inputs of AV2 § 7.20.4")]
fn scalar_classify_cell<T: ReconSample>(
    rows: &[&[T]],
    origin: isize,
    params: &PcWienerClassifyParams,
    cx: isize,
    cy: isize,
    skip_grid: &[u8],
    skip_w: usize,
    subclasses: &[u8; PC_WIENER_LUT_CLASSES],
) -> u8 {
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y - origin) as usize][(x - origin) as usize].to_u16())
    };
    let mut f = [0i32; NUM_FEATURES];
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
    let offsets = scalar_qval_tx_skip_offsets(
        params.base_q_idx,
        i32::from(scalar_skip_sum(params, [cx, cy], skip_grid, skip_w)) * NORMALIZER[NUM_FEATURES],
        params.bit_depth,
    );
    let mut lut_input = 0usize;
    for i in 0..NUM_FEATURES {
        let nf = round2_i32(f[i] * NORMALIZER[i], scale_shift);
        let q = (round2_signed_i32(nf + offsets[i], PREC_FEATURE).clamp(0, 255) >> 5) as usize;
        lut_input += q << (9 - 3 * i);
    }
    subclasses[usize::from(PC_WIENER_LUT_TO_CLASS[lut_input])]
}

#[allow(
    dead_code,
    reason = "Used by both the library unit tests and the public integration fixture."
)]
pub(crate) fn scalar_classify_grid<T: ReconSample>(
    rows: &[&[T]],
    params: &PcWienerClassifyParams,
    (cols, height): (usize, usize),
    skip: &[u8],
    table: &[u8; PC_WIENER_LUT_CLASSES],
) -> Vec<u8> {
    let origin = -(PC_WIENER_CLASSIFY_READ_RADIUS as isize);
    (0..cols * height)
        .map(|i| {
            scalar_classify_cell(
                rows,
                origin,
                params,
                (4 * (i % cols)) as isize,
                (4 * (i / cols)) as isize,
                skip,
                cols + 4,
                table,
            )
        })
        .collect()
}

#[allow(
    dead_code,
    reason = "Used by both the library unit tests and the public integration fixture."
)]
pub(crate) fn scalar_filter_block<T: ReconSample>(
    out: &mut [T],
    params: &PcWienerFilter<'_>,
    rows: &[&[T]],
    col_off: usize,
) {
    const R: isize = PC_WIENER_FILTER_TAP_RADIUS as isize;
    let filters = &PC_WIENER_FILTERS[params.filter_set_index];
    let sub_cols = params.width.div_ceil(BLOCK_SIZE);
    let max = i32::from(params.bit_depth.max_sample());
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y + R) as usize][col_off + (x + R) as usize].to_u16())
    };
    for r in 0..params.height {
        for c in 0..params.width {
            let cls = usize::from(params.subclasses[(r / 4) * sub_cols + c / 4]);
            let coeffs = &filters[cls];
            let center = at(c as isize, r as isize);
            let mut sum = (center << PREC_BITS) + center * i32::from(coeffs[12]);
            for (&(dy, dx), &coeff) in TAPS.iter().zip(coeffs) {
                sum += (at(c as isize + dx, r as isize + dy)
                    + at(c as isize - dx, r as isize - dy))
                    * i32::from(coeff);
            }
            let sample = round2_i32(sum, PREC_BITS).clamp(0, max) as u16;
            out[r * params.output_stride + c] = T::try_from_u16(sample).unwrap();
        }
    }
}
