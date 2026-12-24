// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 9.6 kernel tables of the AVX2 transform as `pmaddwd` pairs and the `pshufb` orders that read them; their identities are checked at compile time.

use splot_tables::tables::transform_1d::{
    ADST_KERNEL4, ADST_KERNEL8, ADST_KERNEL16, DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16,
    DCT_KERNEL32, DDTX_KERNEL8, DDTX_KERNEL16, FDST_KERNEL4, FDST_KERNEL8, FDST_KERNEL16,
};

use super::Basis::{self, Direct, Odd, Reversed};

const fn pair_kernel<const N: usize, const W: usize, const H: usize>(
    kernel: &[[i32; N]; N],
    basis: Basis,
) -> [[u32; W]; H] {
    assert!(W == 2 * H && W == basis.size(N));
    let mut out = [[0; W]; H];
    let mut q = 0;
    while q < H {
        let mut i = 0;
        while i < W {
            let [low, high] = basis.pair(kernel, q, i);
            out[q][i] = pack(low, high);
            i += 1;
        }
        q += 1;
    }
    out
}

const fn diagonal<const N: usize>() -> [[i32; N]; N] {
    let scale = super::identity_scale(N);
    let mut out = [[0; N]; N];
    let mut i = 0;
    while i < N {
        out[i][i] = scale;
        i += 1;
    }
    out
}

pub(super) static IDENTITY4: [[u32; 4]; 2] = pair_kernel(&diagonal::<4>(), Direct);
pub(super) static IDENTITY8: [[u32; 8]; 4] = pair_kernel(&diagonal::<8>(), Direct);
pub(super) static DCT4: [[u32; 4]; 2] = pair_kernel(&DCT_KERNEL4, Direct);
pub(super) static ADST4: [[u32; 4]; 2] = pair_kernel(&ADST_KERNEL4, Direct);
pub(super) static FDST4: [[u32; 4]; 2] = pair_kernel(&FDST_KERNEL4, Direct);
pub(super) static DCT8: [[u32; 8]; 4] = pair_kernel(&DCT_KERNEL8, Direct);
pub(super) static ADST8: [[u32; 8]; 4] = pair_kernel(&ADST_KERNEL8, Direct);
pub(super) static FDST8: [[u32; 8]; 4] = pair_kernel(&FDST_KERNEL8, Direct);
pub(super) static DDTX8: [[u32; 8]; 4] = pair_kernel(&DDTX_KERNEL8, Direct);
pub(super) static FDDT8: [[u32; 8]; 4] = pair_kernel(&DDTX_KERNEL8, Reversed);
pub(super) static DCT16: [[u32; 16]; 8] = pair_kernel(&DCT_KERNEL16, Direct);
pub(super) static ADST16: [[u32; 16]; 8] = pair_kernel(&ADST_KERNEL16, Direct);
pub(super) static FDST16: [[u32; 16]; 8] = pair_kernel(&FDST_KERNEL16, Direct);
pub(super) static DDTX16: [[u32; 16]; 8] = pair_kernel(&DDTX_KERNEL16, Direct);
pub(super) static FDDT16: [[u32; 16]; 8] = pair_kernel(&DDTX_KERNEL16, Reversed);
pub(super) static DCT32: [[u32; 32]; 16] = pair_kernel(&DCT_KERNEL32, Direct);

/// The two-level 32-point pass and the 16-point pass both consume
/// pairs of even and odd rows of the 16-point basis.
pub(super) static DCT32_EVEN: [[[u32; 8]; 2]; 4] = [
    [DCT8[0], ODD16[0]],
    [DCT8[1], ODD16[1]],
    [DCT8[2], ODD16[2]],
    [DCT8[3], ODD16[3]],
];

pub(super) static DCT16_SPLIT: [[u32; 16]; 8] = {
    let mut out = [[0; 16]; 8];
    let mut i = 0;
    while i < 8 {
        out[i]
            .split_at_mut(8)
            .0
            .copy_from_slice(&DCT32_EVEN[i / 2][i % 2]); // splot-copy-ok: pad packed DCT weights at compile time
        i += 1;
    }
    out
};

pub(super) static DCT32_ODD: [[[u32; 8]; 2]; 8] = {
    let mut out = [[[0; 8]; 2]; 8];
    let mut i = 0;
    while i < 8 {
        let mut j = 0;
        while j < 8 {
            out[i][0][j] = ODD32[i][j];
            out[i][1][j] = ODD32[i][15 - j];
            j += 1;
        }
        i += 1;
    }
    out
};

pub(super) const TWO_LEVEL_ORDER: [u8; 32] = byte_order([0, 4, 2, 6, 1, 3, 5, 7]);
pub(super) const SPLIT_ORDER: [u8; 32] = byte_order([0, 2, 1, 3, 4, 6, 5, 7]);

const fn byte_order(words: [u8; 8]) -> [u8; 32] {
    let mut order = [0; 32];
    let mut i = 0;
    while i < 32 {
        order[i] = 2 * words[i % 16 / 2] + (i % 2) as u8;
        i += 1;
    }
    order
}

pub(super) const fn pack(low: i16, high: i16) -> u32 {
    (low as u16 as u32) | ((high as u16 as u32) << 16)
}

pub(super) static ODD4: [[u32; 2]; 1] = pair_kernel(&DCT_KERNEL4, Odd);
pub(super) static ODD8: [[u32; 4]; 2] = pair_kernel(&DCT_KERNEL8, Odd);
pub(super) static ODD16: [[u32; 8]; 4] = pair_kernel(&DCT_KERNEL16, Odd);
pub(super) static ODD32: [[u32; 16]; 8] = pair_kernel(&DCT_KERNEL32, Odd);

const fn dct_pairs(m: usize) -> [(u8, u8); 16] {
    let mut out = [(0u8, 1u8); 16];
    let (mut len, mut size) = (1, 2);
    while size < m {
        let mut i = 0;
        while i < len {
            out[i] = (2 * out[i].0, 2 * out[i].1);
            i += 1;
        }
        size *= 2;
        let mut p = 0;
        while p < size / 4 {
            out[len + p] = ((4 * p + 1) as u8, (4 * p + 3) as u8);
            p += 1;
        }
        len += size / 4;
    }
    out
}

pub(super) const fn low_indices(h: usize) -> [usize; 3] {
    [0, h / 4, h / 8]
}

const fn low_pairs<const N: usize>(kernel: &[[i32; N]; N]) -> [[u32; 3]; N] {
    let pairs = dct_pairs(N);
    let mut weights = [[0; 3]; N];
    let mut r = 0;
    while r < N {
        let mut i = 0;
        while i < 3 {
            let (a, b) = pairs[low_indices(N)[i]];
            weights[r][i] = pack(
                Direct.weight(kernel, a as usize, r),
                Direct.weight(kernel, b as usize, r),
            );
            i += 1;
        }
        r += 1;
    }
    weights
}

pub(super) static LOW8: [[u32; 3]; 8] = low_pairs(&DCT_KERNEL8);
pub(super) static LOW16: [[u32; 3]; 16] = low_pairs(&DCT_KERNEL16);
pub(super) static LOW32: [[u32; 3]; 32] = low_pairs(&DCT_KERNEL32);

pub(super) type RowPairs = [[u8; 3]; 16];

const fn row_pairs(dct: bool) -> [RowPairs; 4] {
    let mut out = [[[u8::MAX; 3]; 16]; 4];
    let mut size = 0;
    while size < out.len() {
        let half = 2 << size;
        let pairs = dct_pairs(2 * half);
        let (mut len, mut i) = (0, 0);
        while i < 2 * half * half {
            let q = i % half;
            let (a, b) = [(2 * q as u8, 2 * q as u8 + 1), pairs[q]][dct as usize];
            if a as usize == i / half {
                out[size][len] = [a, b, q as u8];
                len += 1;
            }
            i += 1;
        }
        size += 1;
    }
    out
}

pub(super) static ROW_PAIRS: [[RowPairs; 4]; 2] = [row_pairs(false), row_pairs(true)];

const fn interleave(reversed: bool) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        let pair = (i % 16) / 4;
        let sample = if reversed { 3 - pair } else { pair } + 4 * ((i % 4) / 2);
        out[i] = (2 * sample + i % 2) as u8;
        i += 1;
    }
    out
}

pub(super) static INTERLEAVE: [u8; 32] = interleave(false);
pub(super) static INTERLEAVE_REVERSED: [u8; 32] = interleave(true);
