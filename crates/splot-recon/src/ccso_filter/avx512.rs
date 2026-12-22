// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 10-bit CCSO unit filter kernel: 32-lane `u16` `vpermi2w` LUT.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_i16x32, load_u16x32, store_u16x32};

use super::CcsoRowConfig;

const EVEN_W_IDX: [i16; 32] = [
    0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48,
    50, 52, 54, 56, 58, 60, 62,
];

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_luma_u16_32(row: &[u16], off: usize, sub_x: usize, even_idx: __m512i) -> __m512i {
    if sub_x == 0 {
        if let Some(c) = row.get(off..).and_then(<[u16]>::first_chunk::<32>) {
            return load_u16x32(c);
        }
        return _mm512_setzero_si512();
    }
    if let (Some(c0), Some(c1)) = (
        row.get(off..).and_then(<[u16]>::first_chunk::<32>),
        row.get(off + 32..).and_then(<[u16]>::first_chunk::<32>),
    ) {
        _mm512_permutex2var_epi16(load_u16x32(c0), even_idx, load_u16x32(c1))
    } else {
        _mm512_setzero_si512()
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clamp_luma_row_off(
    yl: isize,
    min_ly: usize,
    max_ly: usize,
    luma_oy: usize,
    luma_rows: usize,
    luma_s: usize,
) -> Option<usize> {
    let clamped = yl.clamp(min_ly as isize, max_ly as isize) as usize;
    let local = clamped.checked_sub(luma_oy)?;
    if local >= luma_rows {
        return None;
    }
    local.checked_mul(luma_s)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
pub(crate) fn ccso_unit_u16_v4(
    dst: &mut [u16],
    dst_geom: (usize, usize, usize),
    luma: &[u16],
    luma_geom: (usize, usize, usize, usize),
    y_range: (usize, usize),
    col_span: (usize, usize),
    luma_y_clamp: (usize, usize),
    sub_y: usize,
    bo_only: bool,
    config: &CcsoRowConfig,
) -> bool {
    let (_, dst_s, dst_oy) = dst_geom;
    let (luma_w, luma_s, luma_oy, luma_rows) = luma_geom;
    let (y_start, y_end) = y_range;
    let (first, end32) = col_span;
    let (min_ly, max_ly) = luma_y_clamp;
    let sub_x = config.sub_x;
    let has_edges = !bo_only;
    let ([dx0, dx1], [dy0, dy1]) = if has_edges {
        let [(x0, y0), (x1, y1)] = config.sample_offsets;
        ([x0, x1], [y0, y1])
    } else {
        ([0; 2], [0; 2])
    };
    let blocks = config.lut_blocks;
    let mut lut_words = [0i16; 96];
    let mut i = 0usize;
    while i < 80 {
        lut_words[i] = i16::from(config.offset_lut[i] as i8);
        i += 1;
    }
    let lut0 = load_i16x32(&[
        lut_words[0],
        lut_words[1],
        lut_words[2],
        lut_words[3],
        lut_words[4],
        lut_words[5],
        lut_words[6],
        lut_words[7],
        lut_words[8],
        lut_words[9],
        lut_words[10],
        lut_words[11],
        lut_words[12],
        lut_words[13],
        lut_words[14],
        lut_words[15],
        lut_words[16],
        lut_words[17],
        lut_words[18],
        lut_words[19],
        lut_words[20],
        lut_words[21],
        lut_words[22],
        lut_words[23],
        lut_words[24],
        lut_words[25],
        lut_words[26],
        lut_words[27],
        lut_words[28],
        lut_words[29],
        lut_words[30],
        lut_words[31],
    ]);
    let lut1 = load_i16x32(&[
        lut_words[32],
        lut_words[33],
        lut_words[34],
        lut_words[35],
        lut_words[36],
        lut_words[37],
        lut_words[38],
        lut_words[39],
        lut_words[40],
        lut_words[41],
        lut_words[42],
        lut_words[43],
        lut_words[44],
        lut_words[45],
        lut_words[46],
        lut_words[47],
        lut_words[48],
        lut_words[49],
        lut_words[50],
        lut_words[51],
        lut_words[52],
        lut_words[53],
        lut_words[54],
        lut_words[55],
        lut_words[56],
        lut_words[57],
        lut_words[58],
        lut_words[59],
        lut_words[60],
        lut_words[61],
        lut_words[62],
        lut_words[63],
    ]);
    let lut2 = load_i16x32(&[
        lut_words[64],
        lut_words[65],
        lut_words[66],
        lut_words[67],
        lut_words[68],
        lut_words[69],
        lut_words[70],
        lut_words[71],
        lut_words[72],
        lut_words[73],
        lut_words[74],
        lut_words[75],
        lut_words[76],
        lut_words[77],
        lut_words[78],
        lut_words[79],
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ]);
    let even_idx = load_i16x32(&EVEN_W_IDX);
    let q16 = _mm512_set1_epi16(config.quant_step as i16);
    let bshift_xmm = _mm_cvtsi32_si128(i32::from(config.band_shift));
    let w0 = _mm512_set1_epi16((config.max_edge_interval * config.max_band) as i16);
    let w1 = _mm512_set1_epi16(config.max_band as i16);
    let zero = _mm512_setzero_si512();
    let max_v = _mm512_set1_epi16(config.max_sample as i16);
    let c64 = _mm512_set1_epi16(64);
    let edge_clf = config.edge_clf;

    let luma_step = 32usize << sub_x;
    let c_x0 = first << sub_x;
    let (Some(t0_x0), Some(t1_x0)) = (c_x0.checked_add_signed(dx0), c_x0.checked_add_signed(dx1))
    else {
        return false;
    };
    let groups = (end32 - first) / 32;
    let mut y3 = y_start;
    while y3 < y_end {
        let yl = (y3 << sub_y) as isize;
        let Some(c_off) = clamp_luma_row_off(yl, min_ly, max_ly, luma_oy, luma_rows, luma_s) else {
            return false;
        };
        let (r0_off, r1_off) = if has_edges {
            let (Some(a), Some(b)) = (
                clamp_luma_row_off(yl + dy0, min_ly, max_ly, luma_oy, luma_rows, luma_s),
                clamp_luma_row_off(yl + dy1, min_ly, max_ly, luma_oy, luma_rows, luma_s),
            ) else {
                return false;
            };
            (a, b)
        } else {
            (c_off, c_off)
        };
        let (Some(c_row), Some(r0_row), Some(r1_row)) = (
            luma.get(c_off..c_off + luma_w),
            luma.get(r0_off..r0_off + luma_w),
            luma.get(r1_off..r1_off + luma_w),
        ) else {
            return false;
        };
        let Some(dst_off) = (y3 - dst_oy).checked_mul(dst_s) else {
            return false;
        };
        let mut g = 0usize;
        while g < groups {
            let lx = g * luma_step;
            let cv = load_luma_u16_32(c_row, c_x0 + lx, sub_x, even_idx);
            let mut idx = _mm512_srl_epi16(cv, bshift_xmm);
            if has_edges {
                let r0 = load_luma_u16_32(r0_row, t0_x0 + lx, sub_x, even_idx);
                let r1 = load_luma_u16_32(r1_row, t1_x0 + lx, sub_x, even_idx);
                let m0 = _mm512_cmpge_epu16_mask(_mm512_adds_epu16(r0, q16), cv);
                idx = _mm512_mask_add_epi16(idx, m0, idx, w0);
                let m1 = _mm512_cmpge_epu16_mask(_mm512_adds_epu16(r1, q16), cv);
                idx = _mm512_mask_add_epi16(idx, m1, idx, w1);
                if !edge_clf {
                    let t = _mm512_adds_epu16(cv, q16);
                    let m0h = _mm512_cmpgt_epu16_mask(r0, t);
                    idx = _mm512_mask_add_epi16(idx, m0h, idx, w0);
                    let m1h = _mm512_cmpgt_epu16_mask(r1, t);
                    idx = _mm512_mask_add_epi16(idx, m1h, idx, w1);
                }
            }
            let off = if blocks <= 2 {
                _mm512_permutexvar_epi16(idx, lut0)
            } else if blocks <= 4 {
                _mm512_permutex2var_epi16(lut0, idx, lut1)
            } else {
                let o01 = _mm512_permutex2var_epi16(lut0, idx, lut1);
                let hi_m = _mm512_cmpge_epu16_mask(idx, c64);
                _mm512_mask_permutexvar_epi16(o01, hi_m, idx, lut2)
            };
            let d_at = dst_off + first + g * 32;
            let Some(slot) = dst.get_mut(d_at..).and_then(<[u16]>::first_chunk_mut::<32>) else {
                return false;
            };
            let sum = _mm512_add_epi16(load_u16x32(slot), off);
            let res = _mm512_min_epi16(_mm512_max_epi16(sum, zero), max_v);
            store_u16x32(slot, res);
            g += 1;
        }
        y3 += 1;
    }
    true
}
