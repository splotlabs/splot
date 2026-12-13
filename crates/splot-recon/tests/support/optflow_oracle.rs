// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::BitDepth;

fn rounded_shift(value: i64, shift: u32) -> i64 {
    let divisor = 1i64 << shift;
    value.signum() * ((value.abs() + divisor / 2) / divisor)
}

fn msb(value: i64) -> i32 {
    value.abs().checked_ilog2().unwrap_or(0) as i32
}

/// Computes the § 7.13.3.22 Div_Lut entry with its rounding rule.
pub(super) fn reciprocal(denominator: i64) -> (i64, i32) {
    if denominator == 1 {
        return (1, 0);
    }
    let exponent = msb(denominator);
    let base = 1i64 << exponent;
    let fraction = (128 * (denominator - base) + base / 2) / base;
    let divisor = 128 + fraction;
    ((65_536 + divisor / 2) / divisor, exponent + 9)
}

pub(super) fn approximate_quotient(numerator: i64, (inverse, shift): (i64, i32)) -> i64 {
    let reduction = (msb(numerator) + msb(inverse) + 4 - 26).max(0);
    let magnitude = rounded_shift(numerator.abs(), reduction as u32);
    let exponent = 3 + reduction - shift;
    let quotient = if exponent < -30 {
        let reduced = rounded_shift(magnitude, (-exponent - 30) as u32);
        rounded_shift(reduced * inverse, 30)
    } else if exponent < 0 {
        rounded_shift(magnitude * inverse, (-exponent) as u32)
    } else {
        (magnitude * inverse) << exponent
    };
    numerator.signum() * quotient
}

/// Solves the § 7.13.3.12 normal equations in widened arithmetic.
pub(super) fn displacement(sums: [i64; 5], distances: [i64; 2]) -> [[i32; 2]; 2] {
    let bits = sums.map(|value| 1 + msb(value));
    let product_bits =
        [(0, 1), (1, 3), (2, 4), (0, 4), (2, 3)].map(|(left, right)| bits[left] + bits[right]);
    let width = product_bits.into_iter().fold(0, i32::max);
    let shift = ((width - 23).max(0) / 2) as u32;
    let [xx, yy, xy, xd, yd] = sums.map(|value| rounded_shift(value, shift));
    let determinant = xx * yy - xy * xy;
    if determinant <= 0 {
        return [[0; 2]; 2];
    }
    let inverse = reciprocal(determinant);
    let row = approximate_quotient(xy * xd - xx * yd, inverse);
    let col = approximate_quotient(xy * yd - yy * xd, inverse);
    distances.map(|distance| [row, col].map(|value| (value * distance).clamp(-16, 16) as i32))
}

/// Returns the § 7.13.3.9–.12 displacement for each optical-flow unit.
pub(super) fn spec_deltas(
    preds: [&[u16]; 2],
    starts: [usize; 2],
    stride: usize,
    [width, height]: [usize; 2],
    unit: usize,
    bit_depth: BitDepth,
    distances: [i32; 2],
) -> Vec<[[i32; 2]; 2]> {
    if distances.contains(&0) {
        return vec![[[0; 2]; 2]; width / unit * (height / unit)];
    }
    let [first, second] = distances.map(i64::from);
    let depths = [first.abs(), second.abs()];
    let order = [depths[0] > depths[1], depths[1] > depths[0]];
    let reduced = [first.signum(), second.signum()];
    let distances = core::array::from_fn(|r| reduced[r] * (1 + i64::from(order[r])));
    let shift = u32::from(bit_depth.bits() - 8);
    let max = (1i64 << bit_depth.bits()) - 1;
    let samples = |row: usize, col: usize| {
        core::array::from_fn::<_, 2, _>(|r| {
            i64::from(preds[r][starts[r] + row * stride + col]).min(max)
        })
    };
    let weighted = |row, col| {
        let [a, b] = samples(row, col);
        rounded_shift(distances[0] * a - distances[1] * b, shift)
    };
    let gradient = |row: usize, col: usize, vertical: bool| {
        let (at, extent) = if vertical {
            (row, height)
        } else {
            (col, width)
        };
        let first = (at / 16 * 16) as i32;
        let last = (first + 16).min(extent as i32) - 1;
        let tap = |delta: i32| {
            let index = (at as i32 + delta).clamp(first, last) as usize;
            if vertical {
                weighted(index, col)
            } else {
                weighted(row, index)
            }
        };
        let difference = 42 * (tap(1) - tap(-1)) - 5 * (tap(2) - tap(-2));
        let shift = if (first + 1..last).contains(&(at as i32)) {
            7
        } else {
            6
        };
        rounded_shift(difference, shift)
    };
    let mut deltas = Vec::new();
    let area = (unit * unit) as i64;
    for first_row in (0..height).step_by(unit) {
        for first_col in (0..width).step_by(unit) {
            let mut sums = [area, area, 0, 0, 0];
            for row in first_row..first_row + unit {
                for col in first_col..first_col + unit {
                    let x = gradient(row, col, false);
                    let y = gradient(row, col, true);
                    let [a, b] = samples(row, col);
                    let difference = rounded_shift(a - b, shift);
                    for (total, product) in
                        sums.iter_mut()
                            .zip([x * x, y * y, x * y, x * difference, y * difference])
                    {
                        *total += product;
                    }
                }
            }
            deltas.push(displacement(sums, distances));
        }
    }
    deltas
}
