// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.2 1D inverse transform processes.

use splot_tables::tables::transform_1d::{
    ADST_KERNEL4, ADST_KERNEL8, ADST_KERNEL16, DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16,
    DCT_KERNEL32, DDTX_KERNEL8, DDTX_KERNEL16, FDST_KERNEL4, FDST_KERNEL8, FDST_KERNEL16,
};

use crate::{BitDepth, Result};
use fearless_simd::{Bytes as _, Simd, SimdBase as _, i32x4};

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
    let kernel = select_kernel(src.len(), tx_type)
        .ok_or_else(|| crate::error::param_err("InvalidInverseTransformSize"))?;
    if out.len() != src.len() {
        return Err(crate::error::len_err(0, 0));
    }
    #[cfg(target_arch = "x86_64")]
    let floor = fearless_simd::Level::baseline().as_sse2();
    #[cfg(target_arch = "aarch64")]
    let floor = fearless_simd::Level::baseline().as_neon();
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let floor = Some(fearless_simd::Fallback::new());
    let simd = floor.ok_or_else(|| crate::error::param_err("MissingSimdBaseline"))?;
    let pass = (shift, col_tx, bit_depth);
    match kernel {
        Kernel1d::N4(k) => kernel_transform::<1, 4>(simd, src, k, false, pass, out),
        Kernel1d::N8(k, rev) => kernel_transform::<2, 8>(simd, src, k, rev, pass, out),
        Kernel1d::N16(k, rev) => kernel_transform::<4, 16>(simd, src, k, rev, pass, out),
        Kernel1d::N32(k) => kernel_transform::<8, 32>(simd, src, k, false, pass, out),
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

impl Kernel1d {
    pub(crate) fn row(self, i: usize) -> (&'static [i32], bool) {
        match self {
            Self::N4(k) => (&k[i], false),
            Self::N8(k, rev) => (&k[i], rev),
            Self::N16(k, rev) => (&k[i], rev),
            Self::N32(k) => (&k[i], false),
        }
    }
}

pub(crate) fn select_kernel(sz: usize, tx_type: InverseTransform1dType) -> Option<Kernel1d> {
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    Some(match (sz, tx_type) {
        (4, Dct) => Kernel1d::N4(&DCT_KERNEL4),
        (4, Adst) => Kernel1d::N4(&ADST_KERNEL4),
        (4, Fdst | Ddtx | Fddt) => Kernel1d::N4(&FDST_KERNEL4),
        (8, Dct) => Kernel1d::N8(&DCT_KERNEL8, false),
        (8, Adst) => Kernel1d::N8(&ADST_KERNEL8, false),
        (8, Fdst) => Kernel1d::N8(&FDST_KERNEL8, false),
        (8, Ddtx | Fddt) => Kernel1d::N8(&DDTX_KERNEL8, tx_type == Fddt),
        (16, Dct) => Kernel1d::N16(&DCT_KERNEL16, false),
        (16, Adst) => Kernel1d::N16(&ADST_KERNEL16, false),
        (16, Fdst) => Kernel1d::N16(&FDST_KERNEL16, false),
        (16, Ddtx | Fddt) => Kernel1d::N16(&DDTX_KERNEL16, tx_type == Fddt),
        (32, _) => Kernel1d::N32(&DCT_KERNEL32),
        _ => return None,
    })
}

/// The largest sum is bounded by 32 × 126 × 2¹⁷, so shifts of 31 or more round to zero.
fn kernel_transform<const M: usize, const N: usize>(
    simd: impl Simd,
    src: &[i32],
    kernel: &[[i32; N]; N],
    reversed: bool,
    (shift, col_tx, bit_depth): (u8, bool, BitDepth),
    out: &mut [i32],
) {
    const { assert!(N == M * 4) };
    let in_bound = 1i32 << (bit_depth.bits() + 7);
    let out_bound = if col_tx { in_bound >> 7 } else { in_bound };
    let shift = u32::from(shift).min(31);
    let mut acc = [i32x4::splat(simd, ((1u32 << shift) >> 1) as i32); M];
    for (&coeff, row) in src.iter().zip(kernel) {
        if coeff == 0 {
            continue;
        }
        let c = i32x4::splat(simd, coeff).max(-in_bound).min(in_bound - 1);
        for (sum, chunk) in acc.iter_mut().zip(row.as_chunks::<4>().0) {
            let w = i32x4::load_array_ref(simd, chunk);
            *sum += if bit_depth == BitDepth::Eight {
                simd.pairwise_dot_product_i16x8((w & 0xffff).bitcast(), c.bitcast())
            } else {
                w * c
            };
        }
    }
    if reversed {
        acc.reverse();
    }
    for (dst, sum) in out.as_chunks_mut::<4>().0.iter_mut().zip(acc) {
        let sum = if reversed { sum.reverse() } else { sum };
        let clipped = (sum >> shift).max(-out_bound).min(out_bound - 1);
        clipped.store_array(dst);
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
                let k = match select_kernel(sz, tx).unwrap() {
                    Kernel1d::N4(k) => k.as_flattened(),
                    Kernel1d::N8(k, _) => k.as_flattened(),
                    Kernel1d::N16(k, _) => k.as_flattened(),
                    Kernel1d::N32(k) => k.as_flattened(),
                };
                let flip = tx == Fddt && matches!(sz, 8 | 16);
                let cases = [(0u8, true, B8), (7, true, B10), (12, false, B8)];
                for (sh, col, bd) in cases
                    .into_iter()
                    .chain([31, 32, 63].map(|sh| (sh, false, B10)))
                {
                    let bits = u32::from(bd.bits());
                    let (bnd, ob) = (1i32 << (bits + 7), 1i32 << (bits + if col { 0 } else { 7 }));
                    for pat in [
                        vec![0; sz],
                        vec![bnd - 1; sz],
                        vec![i32::MIN; sz],
                        vec![i32::MAX; sz],
                        [-bnd, bnd - 1].repeat(sz / 2),
                        (0..sz)
                            .map(|_| (crate::lcg_next(&mut lcg) as i32 % 40_000) - 17_331)
                            .collect(),
                    ] {
                        let cl: Vec<_> = pat.iter().map(|&v| v.clamp(-bnd, bnd - 1)).collect();
                        let exp: Vec<_> = (0..sz)
                            .map(|idx| {
                                let x = if flip { sz - 1 - idx } else { idx };
                                let sum: i64 = cl
                                    .iter()
                                    .zip(k.chunks_exact(sz))
                                    .map(|(&v, r)| i64::from(v) * i64::from(r[x]))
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
