// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{PlaneSlice, ReconSample, WarpPredictBlockParams};
use splot_core::tables::warp_filter::{EXT_WARPED_FILTERS, WARPED_FILTERS};

fn project(p: &WarpPredictBlockParams, x: i32, y: i32) -> [i64; 2] {
    let [tx, ty, xx, xy, yx, yy] = p.warp_params.map(i64::from);
    let x = i64::from(x) << p.subsampling_x;
    let y = i64::from(y) << p.subsampling_y;
    [
        (tx + xx * x + xy * y) >> p.subsampling_x,
        (ty + yx * x + yy * y) >> p.subsampling_y,
    ]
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
    i32::from(plane.row(y.min(plane.height() - 1))[x.min(plane.width() - 1)].to_u16())
}

/// Predicts an 8×8 section using the fixed models’ AV2 reduced shear values.
pub(crate) fn section<T: ReconSample>(
    plane: &PlaneSlice<'_, T>,
    p: &WarpPredictBlockParams,
    shift: u32,
) -> [i32; 64] {
    let shear = match p.warp_params {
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
    section_with_shear(plane, p, shift, shear)
}

pub(crate) fn section_with_shear<T: ReconSample>(
    plane: &PlaneSlice<'_, T>,
    p: &WarpPredictBlockParams,
    shift: u32,
    [alpha, beta, gamma, delta]: [i32; 4],
) -> [i32; 64] {
    let center = project(p, p.block_x + 4, p.block_y + 4);
    let [ix, iy] = center.map(|q| (q >> 16) as i32);
    let [fx, fy] = center.map(|q| (q & 65_535) as i32);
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
    let axis = |center, scale: i32| {
        let scaled: i64 = (center - 2 * 65_536) * i64::from(scale);
        let origin = scaled.signum() * ((scaled.abs() + 8192) >> 14);
        let step = ((i64::from(scale) + 8) >> 4) << 6;
        (origin, step)
    };
    let (left, dx) = axis(x, p.reference_scale_x);
    let (top, dy) = axis(y, p.reference_scale_y);
    let phase = |q: i64| &EXT_WARPED_FILTERS[(((q & 65_535) + 512) >> 10) as usize];
    std::array::from_fn(|i| {
        let qx = left + (i % 4) as i64 * dx;
        let qy = top + (i / 4) as i64 * dy;
        let [ix, iy] = [qx, qy].map(|q| (q >> 16) as i32 - 2);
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
