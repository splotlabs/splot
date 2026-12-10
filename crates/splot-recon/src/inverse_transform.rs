// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.2 1D inverse transform processes.

use splot_tables::tables::transform_1d::{
    ADST_KERNEL4, ADST_KERNEL8, ADST_KERNEL16, DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16,
    DCT_KERNEL32, DDTX_KERNEL8, DDTX_KERNEL16, FDST_KERNEL4, FDST_KERNEL8, FDST_KERNEL16,
};

use crate::math::round2_i32;
use crate::{BitDepth, ReconError, Result};

/// AV2 § 7.15.4.1 Table 7.1 kernel-based 1D inverse transform type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InverseTransform1dType {
    /// `DCT` (Table 7.1 value 0).
    Dct,
    /// `ADST` (Table 7.1 value 2).
    Adst,
    /// `FDST` (Table 7.1 value 3).
    Fdst,
    /// `DDTX` (Table 7.1 value 4).
    Ddtx,
    /// `FDDT` (Table 7.1 value 5) — the flipped `DDTX` (the § 7.15.2.1 `else` branch, indexing the `DDTX` kernel column in reverse).
    Fddt,
}

/// Applies the AV2 § 7.15.2.1 1D inverse transform to `src`, writing `out`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn inverse_transform_1d(
    src: &[i32],
    tx_type: InverseTransform1dType,
    shift: u8,
    col_tx: bool,
    bit_depth: BitDepth,
    out: &mut [i32],
) -> Result<()> {
    let sz = src.len();
    let Some(kernel) = select_kernel(sz, tx_type) else {
        return Err(ReconError::InvalidParameter {
            context: "InvalidInverseTransformSize",
        });
    };
    if out.len() != sz {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }

    match kernel {
        Kernel1d::N4(k) => kernel_transform(src, k, false, shift, col_tx, bit_depth, out),
        Kernel1d::N8(k, rev) => kernel_transform(src, k, rev, shift, col_tx, bit_depth, out),
        Kernel1d::N16(k, rev) => kernel_transform(src, k, rev, shift, col_tx, bit_depth, out),
        Kernel1d::N32(k) => kernel_transform(src, k, false, shift, col_tx, bit_depth, out),
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Kernel1d {
    N4(&'static [[i32; 4]; 4]),
    N8(&'static [[i32; 8]; 8], bool),
    N16(&'static [[i32; 16]; 16], bool),
    N32(&'static [[i32; 32]; 32]),
}

pub(crate) fn select_kernel(sz: usize, tx_type: InverseTransform1dType) -> Option<Kernel1d> {
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    Some(match sz {
        4 => Kernel1d::N4(match tx_type {
            Dct => &DCT_KERNEL4,
            Adst => &ADST_KERNEL4,
            Fdst | Ddtx | Fddt => &FDST_KERNEL4,
        }),
        8 => match tx_type {
            Dct => Kernel1d::N8(&DCT_KERNEL8, false),
            Adst => Kernel1d::N8(&ADST_KERNEL8, false),
            Fdst => Kernel1d::N8(&FDST_KERNEL8, false),
            Ddtx => Kernel1d::N8(&DDTX_KERNEL8, false),
            Fddt => Kernel1d::N8(&DDTX_KERNEL8, true),
        },
        16 => match tx_type {
            Dct => Kernel1d::N16(&DCT_KERNEL16, false),
            Adst => Kernel1d::N16(&ADST_KERNEL16, false),
            Fdst => Kernel1d::N16(&FDST_KERNEL16, false),
            Ddtx => Kernel1d::N16(&DDTX_KERNEL16, false),
            Fddt => Kernel1d::N16(&DDTX_KERNEL16, true),
        },
        32 => Kernel1d::N32(&DCT_KERNEL32),
        _ => return None,
    })
}

#[cfg(any(test, feature = "test-oracle"))]
#[expect(clippy::many_single_char_names)]
#[must_use]
pub(crate) fn inverse_walsh_hadamard(src: [i32; 4], shift: u8) -> [i32; 4] {
    let shift = u32::from(shift).min(i32::BITS - 1);
    let bound = 1 << 17;
    let mut a = src[0].clamp(-bound, bound - 1) >> shift;
    let mut c = src[1].clamp(-bound, bound - 1) >> shift;
    let mut d = src[2].clamp(-bound, bound - 1) >> shift;
    let mut b = src[3].clamp(-bound, bound - 1) >> shift;
    a += c;
    d -= b;
    let e = (a - d) >> 1;
    b = e - b;
    c = e - c;
    a -= b;
    d += c;
    [a, b, c, d]
}

#[cfg(any(test, feature = "test-oracle"))]
pub(crate) fn inverse_identity_transform(
    src: &[i32],
    scale: i32,
    shift: u8,
    col_tx: bool,
    bit_depth: BitDepth,
    out: &mut [i32],
) -> Result<()> {
    if out.len() != src.len() {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    let (lo, hi) = transform_clip_bounds(col_tx, bit_depth);
    let input_bound = transform_input_bound(bit_depth);
    let scale = scale.clamp(0, 362);
    for (slot, &coeff) in out.iter_mut().zip(src) {
        let scaled = coeff.clamp(-input_bound, input_bound - 1) * scale;
        *slot = round2_i32(scaled, u32::from(shift)).clamp(lo, hi);
    }
    Ok(())
}

fn transform_clip_bounds(col_tx: bool, bit_depth: BitDepth) -> (i32, i32) {
    let bound = 1i32 << (u32::from(bit_depth.bits()) + if col_tx { 0 } else { 7 });
    (-bound, bound - 1)
}

fn transform_input_bound(bit_depth: BitDepth) -> i32 {
    1i32 << (u32::from(bit_depth.bits()) + 7)
}

fn kernel_transform<const N: usize>(
    src: &[i32],
    kernel: &[[i32; N]; N],
    reversed: bool,
    shift: u8,
    col_tx: bool,
    bit_depth: BitDepth,
    out: &mut [i32],
) {
    let input_bound = transform_input_bound(bit_depth);
    let (lo, hi) = transform_clip_bounds(col_tx, bit_depth);
    let mut acc = [0i32; N];
    for (&coeff, kernel_row) in src.iter().zip(kernel.iter()) {
        if coeff == 0 {
            continue;
        }
        let c = coeff.clamp(-input_bound, input_bound - 1);
        for (slot, &k) in acc.iter_mut().zip(kernel_row.iter()) {
            *slot += k * c;
        }
    }
    if reversed {
        acc.reverse();
    }
    for (slot, &value) in out.iter_mut().zip(acc.iter()) {
        *slot = round2_i32(value, u32::from(shift)).clamp(lo, hi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};

    fn run(
        src: &[i32],
        tx: InverseTransform1dType,
        shift: u8,
        col: bool,
        bd: BitDepth,
    ) -> Vec<i32> {
        let mut out = vec![0; src.len()];
        inverse_transform_1d(src, tx, shift, col, bd, &mut out).unwrap();
        out
    }

    fn identity(src: &[i32], scale: i32, shift: u8, col: bool, bd: BitDepth) -> Vec<i32> {
        let mut out = vec![0; src.len()];
        inverse_identity_transform(src, scale, shift, col, bd, &mut out).unwrap();
        out
    }

    fn ref_sum(src: &[i32], tx: InverseTransform1dType, sz: usize, i: usize) -> i64 {
        src.iter()
            .enumerate()
            .map(|(j, &c)| {
                let k = match sz {
                    4 => match tx {
                        Dct => DCT_KERNEL4[j][i],
                        Adst => ADST_KERNEL4[j][i],
                        Fdst | Ddtx | Fddt => FDST_KERNEL4[j][i],
                    },
                    8 => match tx {
                        Dct => DCT_KERNEL8[j][i],
                        Adst => ADST_KERNEL8[j][i],
                        Fdst => FDST_KERNEL8[j][i],
                        Ddtx => DDTX_KERNEL8[j][i],
                        Fddt => DDTX_KERNEL8[j][7 - i],
                    },
                    16 => match tx {
                        Dct => DCT_KERNEL16[j][i],
                        Adst => ADST_KERNEL16[j][i],
                        Fdst => FDST_KERNEL16[j][i],
                        Ddtx => DDTX_KERNEL16[j][i],
                        Fddt => DDTX_KERNEL16[j][15 - i],
                    },
                    _ => DCT_KERNEL32[j][i],
                };
                i64::from(k) * i64::from(c)
            })
            .sum()
    }

    fn sym<const N: usize>(k: &[[i32; N]; N]) {
        for (r, row) in k.iter().enumerate() {
            for i in 0..N {
                assert_eq!(row[N - 1 - i], if r % 2 == 0 { row[i] } else { -row[i] });
            }
        }
    }

    #[test]
    fn kernel_1d_walsh_identity_symmetry_and_validation() {
        assert_eq!(run(&[2, 0, 0, 0], Dct, 0, true, BitDepth::Eight), [128; 4]);
        assert_eq!(
            run(&[0, 2, 0, 0], Dct, 0, true, BitDepth::Eight),
            [166, 70, -70, -166]
        );
        assert_eq!(
            run(&[0, 2, 0, 0], Dct, 1, true, BitDepth::Eight),
            [83, 35, -35, -83]
        );
        assert_eq!(
            run(&[0, 100, 0, 0], Dct, 0, true, BitDepth::Eight),
            [255, 255, -256, -256]
        );
        assert_eq!(
            run(&[0, 100, 0, 0], Dct, 0, false, BitDepth::Eight),
            [8300, 3500, -3500, -8300]
        );
        sym(&DCT_KERNEL8);
        sym(&DCT_KERNEL16);
        sym(&DCT_KERNEL32);

        let s8 = [3, -7, 11, -2, 9, 4, -5, 1];
        assert_eq!(
            run(&s8, Fddt, 2, false, BitDepth::Ten),
            run(&s8, Ddtx, 2, false, BitDepth::Ten)
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
        );
        let s4 = [5, -3, 8, 2];
        let f4 = run(&s4, Fdst, 1, false, BitDepth::Eight);
        assert_eq!(
            (
                run(&s4, Ddtx, 1, false, BitDepth::Eight),
                run(&s4, Fddt, 1, false, BitDepth::Eight)
            ),
            (f4.clone(), f4)
        );
        let s32: Vec<i32> = (0..32).map(|j| j - 16).collect();
        let d32 = run(&s32, Dct, 2, false, BitDepth::Ten);
        assert_eq!(
            (
                run(&s32, Adst, 2, false, BitDepth::Ten),
                run(&s32, Fddt, 2, false, BitDepth::Ten)
            ),
            (d32.clone(), d32)
        );

        let mut lcg = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((lcg >> 33) as i32 % 40_000) - 17_331
        };
        for sz in [4usize, 8, 16, 32] {
            for tx in [Dct, Adst, Fdst, Ddtx, Fddt] {
                assert_eq!(run(&vec![0; sz], tx, 3, true, BitDepth::Ten), vec![0; sz]);
                for (shift, col, bd) in [
                    (0u8, true, BitDepth::Eight),
                    (2, false, BitDepth::Ten),
                    (7, true, BitDepth::Ten),
                    (12, false, BitDepth::Eight),
                ] {
                    let mut src: Vec<i32> = (0..sz).map(|_| next()).collect();
                    for s in src.iter_mut().step_by(3) {
                        *s = 0;
                    }
                    let (lo, hi, bound) = {
                        let (l, h) = transform_clip_bounds(col, bd);
                        (l, h, transform_input_bound(bd))
                    };
                    let cl: Vec<i32> = src.iter().map(|&v| v.clamp(-bound, bound - 1)).collect();
                    let exp: Vec<i32> = (0..sz)
                        .map(|i| {
                            let s = ref_sum(&cl, tx, sz, i);
                            let r = if shift == 0 {
                                s
                            } else {
                                ((i128::from(s) + (1i128 << (shift - 1))) >> shift) as i64
                            };
                            r.clamp(i64::from(lo), i64::from(hi)) as i32
                        })
                        .collect();
                    assert_eq!(run(&src, tx, shift, col, bd), exp);
                }
            }
        }
        assert_eq!(inverse_walsh_hadamard([4, 0, 0, 0], 0), [2, 2, 2, 2]);
        assert_eq!(inverse_walsh_hadamard([0, 0, 0, 4], 0), [2, -2, 2, -2]);
        assert_eq!(inverse_walsh_hadamard([8, 0, 0, 0], 1), [2, 2, 2, 2]);
        assert_eq!(inverse_walsh_hadamard([7, 3, 1, 5], 200), [0; 4]);
        assert_eq!(identity(&[10, -4], 181, 8, false, BitDepth::Eight), [7, -3]);
        assert_eq!(identity(&[1000], 256, 0, true, BitDepth::Eight), [255]);
        assert_eq!(identity(&[1000], 256, 0, false, BitDepth::Eight), [32767]);
        assert_eq!(
            identity(&[i32::MIN], i32::MIN, 63, false, BitDepth::Ten),
            [0]
        );
        assert!(matches!(
            inverse_transform_1d(&[0; 5], Dct, 0, true, BitDepth::Eight, &mut [0; 5]),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            inverse_transform_1d(&[0; 4], Dct, 0, true, BitDepth::Eight, &mut [0; 3]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            inverse_identity_transform(&[0; 4], 64, 0, true, BitDepth::Eight, &mut [0; 2]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
}
