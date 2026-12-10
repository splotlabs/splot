// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::SecondaryInverseTransform;
use splot_tables::tables::secondary_transform::{IST_4X4_KERNEL, IST_8X8_KERNEL, STX_SCAN_MAP};

pub(super) fn inverse(params: &SecondaryInverseTransform, coefficients: &[i32], block: &mut [i32]) {
    assert_eq!(coefficients.len(), params.n);
    block.fill(0);
    let stx = params.sec_tx_type - 1;
    let bound = 1i64 << (u32::from(params.bit_depth.bits()) + 7);
    let large = params.w >= 8 && params.h >= 8;
    let (side, width, matrix): (usize, usize, &[i8]) = if large {
        (8, 48, IST_8X8_KERNEL[params.kernel][stx].as_flattened())
    } else {
        (4, 16, IST_4X4_KERNEL[params.kernel][stx].as_flattened())
    };
    let mut scan: Vec<_> = (0..side * side)
        .map(|pos| (pos % side, pos / side))
        .collect();
    scan.sort_unstable_by_key(|&(x, y)| {
        let diagonal = x + y;
        (
            diagonal,
            if diagonal.is_multiple_of(2) {
                x
            } else {
                side - 1 - x
            },
        )
    });
    for column in 0..width {
        let sum: i64 = matrix
            .chunks_exact(width)
            .zip(coefficients)
            .map(|(row, &coefficient)| i64::from(row[column]) * i64::from(coefficient))
            .sum();
        let rounded = (sum.abs() + 64) / 128 * sum.signum();
        let index = if large {
            STX_SCAN_MAP[params.kernel][stx][column] as usize
        } else {
            column
        };
        let (mut x, mut y) = scan[index];
        if params.transpose {
            std::mem::swap(&mut x, &mut y);
        }
        block[y * params.w + x] = rounded.clamp(-bound, bound - 1) as i32;
    }
}
