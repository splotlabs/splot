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
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn inverse_transform_1d(
    src: &[i32],
    tx_type: InverseTransform1dType,
    shift: u8,
    col_tx: bool,
    bit_depth: BitDepth,
    out: &mut [i32],
) -> Result<()> {
    let Some(kernel) = select_kernel(src.len(), tx_type) else {
        return Err(ReconError::InvalidParameter {
            context: "InvalidInverseTransformSize",
        });
    };
    if out.len() != src.len() {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    match kernel {
        Kernel1d::N4(k) => kernel_transform(src, k, false, (shift, col_tx, bit_depth), out),
        Kernel1d::N8(k, rev) => kernel_transform(src, k, rev, (shift, col_tx, bit_depth), out),
        Kernel1d::N16(k, rev) => kernel_transform(src, k, rev, (shift, col_tx, bit_depth), out),
        Kernel1d::N32(k) => kernel_transform(src, k, false, (shift, col_tx, bit_depth), out),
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
        8 => Kernel1d::N8(
            match tx_type {
                Dct => &DCT_KERNEL8,
                Adst => &ADST_KERNEL8,
                Fdst => &FDST_KERNEL8,
                Ddtx | Fddt => &DDTX_KERNEL8,
            },
            tx_type == Fddt,
        ),
        16 => Kernel1d::N16(
            match tx_type {
                Dct => &DCT_KERNEL16,
                Adst => &ADST_KERNEL16,
                Fdst => &FDST_KERNEL16,
                Ddtx | Fddt => &DDTX_KERNEL16,
            },
            tx_type == Fddt,
        ),
        32 => Kernel1d::N32(&DCT_KERNEL32),
        _ => return None,
    })
}

fn kernel_transform<const N: usize>(
    src: &[i32],
    kernel: &[[i32; N]; N],
    reversed: bool,
    (shift, col_tx, bit_depth): (u8, bool, BitDepth),
    out: &mut [i32],
) {
    let bits = u32::from(bit_depth.bits());
    let (in_bound, out_bound) = (
        1i32 << (bits + 7),
        1i32 << (bits + if col_tx { 0 } else { 7 }),
    );
    let mut acc = [0i32; N];
    for (&coeff, row) in src.iter().zip(kernel).filter(|&(&coeff, _)| coeff != 0) {
        let clamped = coeff.clamp(-in_bound, in_bound - 1);
        for (slot, &weight) in acc.iter_mut().zip(row) {
            *slot += weight * clamped;
        }
    }
    if reversed {
        acc.reverse();
    }
    for (slot, value) in out.iter_mut().zip(acc) {
        *slot = round2_i32(value, u32::from(shift)).clamp(-out_bound, out_bound - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transform_reference::{
        inverse_identity_transform as id_tx, inverse_walsh_hadamard as walsh,
    };
    use BitDepth::{Eight as B8, Ten as B10};
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};

    fn run(src: &[i32], tx: InverseTransform1dType, sh: u8, col: bool, bd: BitDepth) -> Vec<i32> {
        let mut out = vec![0; src.len()];
        inverse_transform_1d(src, tx, sh, col, bd, &mut out).unwrap();
        out
    }

    #[test]
    fn kernel_1d_walsh_identity_symmetry_and_validation() {
        assert_eq!(run(&[2, 0, 0, 0], Dct, 0, true, B8), [128; 4]);
        assert_eq!(run(&[0, 2, 0, 0], Dct, 0, true, B8), [166, 70, -70, -166]);
        assert_eq!(
            run(&[0, 100, 0, 0], Dct, 0, true, B8),
            [255, 255, -256, -256]
        );
        let mut lcg = 0x9e37_79b9_7f4a_7c15u64;
        for sz in [4usize, 8, 16, 32] {
            for tx in [Dct, Adst, Fdst, Ddtx, Fddt] {
                let kern = select_kernel(sz, tx).unwrap();
                for (sh, col, bd) in [(0u8, true, B8), (7, true, B10), (12, false, B8)] {
                    let bits = u32::from(bd.bits());
                    let (bnd, ob) = (1i32 << (bits + 7), 1i32 << (bits + if col { 0 } else { 7 }));
                    for pat in [
                        vec![0; sz],
                        vec![bnd - 1; sz],
                        (0..sz)
                            .map(|i| if i % 2 == 0 { -bnd } else { bnd - 1 })
                            .collect(),
                        (0..sz)
                            .map(|_| (crate::lcg_next(&mut lcg) as i32 % 40_000) - 17_331)
                            .collect(),
                    ] {
                        let cl: Vec<_> = pat.iter().map(|&v| v.clamp(-bnd, bnd - 1)).collect();
                        let exp: Vec<_> = (0..sz)
                            .map(|idx| {
                                let sum: i64 = cl
                                    .iter()
                                    .enumerate()
                                    .map(|(row, &cv)| {
                                        let wt = match kern {
                                            Kernel1d::N4(kt) => kt[row][idx],
                                            Kernel1d::N8(kt, rev) => {
                                                kt[row][if rev { 7 - idx } else { idx }]
                                            }
                                            Kernel1d::N16(kt, rev) => {
                                                kt[row][if rev { 15 - idx } else { idx }]
                                            }
                                            Kernel1d::N32(kt) => kt[row][idx],
                                        };
                                        i64::from(wt) * i64::from(cv)
                                    })
                                    .sum();
                                let rnd = if sh == 0 {
                                    sum
                                } else {
                                    ((i128::from(sum) + (1i128 << (sh - 1))) >> sh) as i64
                                };
                                rnd.clamp(i64::from(-ob), i64::from(ob - 1)) as i32
                            })
                            .collect();
                        assert_eq!(run(&pat, tx, sh, col, bd), exp);
                    }
                }
            }
        }
        assert_eq!(
            (walsh([4, 0, 0, 0], 0), walsh([7, 3, 1, 5], 200)),
            ([2; 4], [0; 4])
        );
        let mut out = [0; 2];
        id_tx(&[10, -4], 181, 8, false, B8, &mut out).unwrap();
        assert_eq!(out, [7, -3]);
        assert!(inverse_transform_1d(&[0; 5], Dct, 0, true, B8, &mut [0; 5]).is_err());
        assert!(inverse_transform_1d(&[0; 4], Dct, 0, true, B8, &mut [0; 3]).is_err());
        assert!(id_tx(&[0; 4], 64, 0, true, B8, &mut [0; 2]).is_err());
    }
}
