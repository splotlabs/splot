// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AArch64 NEON CCSO 80-entry table lookup, byte band shift, and saturating signed-offset add.

use core::arch::aarch64::{
    uint8x16_t, uint8x16x4_t, vdupq_n_s8, vdupq_n_u8, vqtbl4q_u8, vqtbx1q_u8, vreinterpretq_s8_u8,
    vshlq_u8, vsqaddq_u8, vsubq_u8,
};

use fearless_simd::{Neon, Simd, SimdBase, SimdInto, u8x16, u8x32};

use super::CCSO_LUT_LEN;

#[derive(Clone, Copy)]
pub(super) struct CcsoLutNeon {
    low64: uint8x16x4_t,
    high16: uint8x16_t,
    blocks: usize,
}

fearless_simd::kernel!(
    #[inline(always)]
    pub(super) fn load_lut(t: Neon, lut: &[u8; CCSO_LUT_LEN], blocks: usize) -> CcsoLutNeon {
        let block = |b: usize| -> uint8x16_t {
            let at = b.min(blocks - 1) * 16;
            u8x16::from_slice(t, &lut[at..at + 16]).into()
        };
        CcsoLutNeon {
            low64: uint8x16x4_t(block(0), block(1), block(2), block(3)),
            high16: block(4),
            blocks,
        }
    }
);

#[inline]
#[target_feature(enable = "neon")]
fn lookup16(lut: CcsoLutNeon, idx: uint8x16_t) -> uint8x16_t {
    let base = vqtbl4q_u8(lut.low64, idx);
    if lut.blocks > 4 {
        vqtbx1q_u8(base, lut.high16, vsubq_u8(idx, vdupq_n_u8(64)))
    } else {
        base
    }
}

fearless_simd::kernel!(
    #[inline(always)]
    pub(super) fn lookup32(t: Neon, lut: CcsoLutNeon, index: u8x32<Neon>) -> u8x32<Neon> {
        let (lo, hi) = t.split_u8x32(index);
        t.combine_u8x16(
            lookup16(lut, lo.into()).simd_into(t),
            lookup16(lut, hi.into()).simd_into(t),
        )
    }
);

fearless_simd::kernel!(
    #[inline(always)]
    pub(super) fn add_u8_32(t: Neon, dst: u8x32<Neon>, offset: u8x32<Neon>) -> u8x32<Neon> {
        let (d0, d1) = t.split_u8x32(dst);
        let (o0, o1) = t.split_u8x32(offset);
        t.combine_u8x16(
            vsqaddq_u8(d0.into(), vreinterpretq_s8_u8(o0.into())).simd_into(t),
            vsqaddq_u8(d1.into(), vreinterpretq_s8_u8(o1.into())).simd_into(t),
        )
    }
);

fearless_simd::kernel!(
    #[inline(always)]
    pub(super) fn band_shift_u8_32(t: Neon, luma: u8x32<Neon>, shift: u32) -> u8x32<Neon> {
        let (l0, l1) = t.split_u8x32(luma);
        let neg = vdupq_n_s8(-(shift as i8));
        t.combine_u8x16(
            vshlq_u8(l0.into(), neg).simd_into(t),
            vshlq_u8(l1.into(), neg).simd_into(t),
        )
    }
);
