// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{PlaneSlice, ReconSample, WarpPredictBlockParams};
use splot_core::tables::warp_filter::{EXT_WARPED_FILTERS, WARPED_FILTERS};

fn project(params: &WarpPredictBlockParams, x: i32, y: i32) -> [i32; 2] {
    let [tx, ty, xx, xy, yx, yy] = params.warp_params;
    [tx + xx * x + xy * y, ty + yx * x + yy * y]
}

fn round(value: i32, shift: u32) -> i32 {
    (value + (1 << (shift - 1))) >> shift
}

fn sample<T: ReconSample>(
    plane: &PlaneSlice<'_, T>,
    p: &WarpPredictBlockParams,
    x: i32,
    y: i32,
) -> i32 {
    let x = x.clamp(p.first_x, p.last_x) as usize;
    let y = y.clamp(p.first_y, p.last_y) as usize;
    i32::from(plane.row(y)[x].to_u16())
}

pub(crate) fn section<T: ReconSample>(
    plane: &PlaneSlice<'_, T>,
    p: &WarpPredictBlockParams,
    shift: u32,
) -> [i32; 64] {
    // These are the AV2 reduced shear values of the three fixed linear models.
    let [alpha, beta, gamma, delta] = match p.warp_params {
        [_, _, 65_536, 0, 0, 65_536] => [0; 4],
        [_, _, 65_792, 0, 192, 65_536] => [256, 0, 192, 0],
        [_, _, scale_x, cross_x, cross_y, scale_y] => {
            assert_eq!(
                [scale_x, cross_x, cross_y, scale_y],
                [66_236, -900, 1100, 64_936]
            );
            [704, -896, 1088, -576]
        }
    };
    let [x, y] = project(p, p.block_x + 4, p.block_y + 4);
    let [ix, iy] = [x >> 16, y >> 16];
    let [fx, fy] = [x & 65_535, y & 65_535];
    let kernel = |phase| &WARPED_FILTERS[(192 + round(phase, 10)) as usize];
    let intermediate: [[i32; 8]; 15] = std::array::from_fn(|r| {
        let dy = r as i32 - 7;
        std::array::from_fn(|col| {
            let dx = col as i32 - 4;
            let filter = kernel(fx + alpha * dx + beta * dy);
            let value = filter
                .iter()
                .enumerate()
                .map(|(tap, &weight)| {
                    i32::from(weight) * sample(plane, p, ix + dx - 3 + tap as i32, iy + dy)
                })
                .sum();
            round(value, 3)
        })
    });
    std::array::from_fn(|i| {
        let (row, col) = (i / 8, i % 8);
        let filter = kernel(fy + gamma * (col as i32 - 4) + delta * (row as i32 - 4));
        let value = filter
            .iter()
            .zip(&intermediate[row..])
            .map(|(&weight, pixels)| i32::from(weight) * pixels[col])
            .sum();
        round(value, shift)
    })
}

#[allow(
    dead_code,
    reason = "The byte section suite uses the affine oracle only."
)]
pub(crate) fn extended<T: ReconSample>(
    plane: &PlaneSlice<'_, T>,
    p: &WarpPredictBlockParams,
    row: usize,
    col: usize,
    shift: u32,
) -> [i32; 16] {
    let [x, y] = project(
        p,
        p.block_x + (col * 4 + 2) as i32,
        p.block_y + (row * 4 + 2) as i32,
    );
    let [sx, sy] = [p.reference_scale_x, p.reference_scale_y].map(|scale| {
        assert!(
            matches!(scale, 16_384 | 32_768),
            "Use a unit or double-scale fixture."
        );
        scale / 16_384
    });
    let phase = |q| &EXT_WARPED_FILTERS[round(q & 65_535, 10) as usize];
    std::array::from_fn(|i| {
        let qx = (x + ((i % 4) as i32 - 2) * 65_536) * sx;
        let qy = (y + ((i / 4) as i32 - 2) * 65_536) * sy;
        let [ix, iy] = [(qx >> 16) - 2, (qy >> 16) - 2];
        let horizontal = |r| {
            let value = phase(qx)
                .iter()
                .enumerate()
                .map(|(tap, &weight)| weight * sample(plane, p, ix + tap as i32, r))
                .sum();
            round(value, 3)
        };
        let value = phase(qy)
            .iter()
            .enumerate()
            .map(|(tap, &weight)| weight * horizontal(iy + tap as i32))
            .sum();
        round(value, shift)
    })
}
