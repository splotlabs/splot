// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 8-bit luma downsample kernel for Wiener NS chroma loop restoration.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x32, load_u8x64, store_u16x16, store_u16x32};

use super::{MODE_BLEND_BOX, MODE_BLEND_VERTICAL, MODE_COPY, MODE_PICK_EVEN};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn downsample_row_u8_v4<const MODE: u8>(out: &mut [u16], top: &[u8], bot: &[u8]) {
    let len = out.len();
    if len >= 32 {
        let mask_ff = _mm512_set1_epi16(0x00FF);
        let mut col = 0usize;
        while col < len {
            let c = col.min(len - 32);
            let Some(slot) = out.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<32>) else {
                return;
            };
            let res = match MODE {
                MODE_PICK_EVEN => {
                    let Some(t) = top.get(c * 2..).and_then(<[u8]>::first_chunk::<64>) else {
                        return;
                    };
                    _mm512_and_si512(load_u8x64(t), mask_ff)
                }
                MODE_BLEND_VERTICAL => {
                    let (Some(t), Some(b)) = (
                        top.get(c * 2..).and_then(<[u8]>::first_chunk::<64>),
                        bot.get(c * 2..).and_then(<[u8]>::first_chunk::<64>),
                    ) else {
                        return;
                    };
                    let te = _mm512_and_si512(load_u8x64(t), mask_ff);
                    let be = _mm512_and_si512(load_u8x64(b), mask_ff);
                    _mm512_srli_epi16::<1>(_mm512_add_epi16(te, be))
                }
                _ => {
                    let (Some(t), Some(b)) = (
                        top.get(c * 2..).and_then(<[u8]>::first_chunk::<64>),
                        bot.get(c * 2..).and_then(<[u8]>::first_chunk::<64>),
                    ) else {
                        return;
                    };
                    let tv = load_u8x64(t);
                    let bv = load_u8x64(b);
                    let ts =
                        _mm512_add_epi16(_mm512_and_si512(tv, mask_ff), _mm512_srli_epi16::<8>(tv));
                    let bs =
                        _mm512_add_epi16(_mm512_and_si512(bv, mask_ff), _mm512_srli_epi16::<8>(bv));
                    _mm512_srli_epi16::<2>(_mm512_add_epi16(ts, bs))
                }
            };
            store_u16x32(slot, res);
            col += 32;
        }
        return;
    }
    if len < 16 {
        return;
    }
    let ones_b256 = _mm256_set1_epi8(1);
    let mask_ff256 = _mm256_set1_epi16(0x00FF);
    let mut col = 0usize;
    while col < len {
        let c = col.min(len - 16);
        let Some(slot) = out.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<16>) else {
            return;
        };
        let res = match MODE {
            MODE_PICK_EVEN => {
                let Some(t) = top.get(c * 2..).and_then(<[u8]>::first_chunk::<32>) else {
                    return;
                };
                _mm256_and_si256(load_u8x32(t), mask_ff256)
            }
            MODE_BLEND_VERTICAL => {
                let (Some(t), Some(b)) = (
                    top.get(c * 2..).and_then(<[u8]>::first_chunk::<32>),
                    bot.get(c * 2..).and_then(<[u8]>::first_chunk::<32>),
                ) else {
                    return;
                };
                let te = _mm256_and_si256(load_u8x32(t), mask_ff256);
                let be = _mm256_and_si256(load_u8x32(b), mask_ff256);
                _mm256_srli_epi16::<1>(_mm256_add_epi16(te, be))
            }
            _ => {
                let (Some(t), Some(b)) = (
                    top.get(c * 2..).and_then(<[u8]>::first_chunk::<32>),
                    bot.get(c * 2..).and_then(<[u8]>::first_chunk::<32>),
                ) else {
                    return;
                };
                let ts = _mm256_maddubs_epi16(load_u8x32(t), ones_b256);
                let bs = _mm256_maddubs_epi16(load_u8x32(b), ones_b256);
                _mm256_srli_epi16::<2>(_mm256_add_epi16(ts, bs))
            }
        };
        store_u16x16(slot, res);
        col += 16;
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn downsample_rows_u8_v4<const MODE: u8>(
    output: &mut [u16],
    output_stride: usize,
    rows: usize,
    source: &[&[u8]],
    scale_y: usize,
) -> bool {
    let blends = MODE == MODE_BLEND_VERTICAL || MODE == MODE_BLEND_BOX;
    let need_w = output_stride * 2;
    let mut r = 0usize;
    while r < rows {
        let sy = scale_y * r;
        let Some(top) = source.get(sy).copied() else {
            return false;
        };
        let bot = if blends {
            let Some(b) = source.get(sy + 1).copied() else {
                return false;
            };
            b
        } else {
            top
        };
        if top.len() < need_w || (blends && bot.len() < need_w) {
            return false;
        }
        let out = &mut output[r * output_stride..(r + 1) * output_stride];
        downsample_row_u8_v4::<MODE>(out, top, bot);
        r += 1;
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn downsample_window_u8_v4(
    mode: u8,
    output: &mut [u16],
    output_stride: usize,
    source: &[&[u8]],
    scale_y: usize,
) -> bool {
    let rows = output.len() / output_stride;
    if output_stride < 16 || rows == 0 || mode == MODE_COPY {
        return false;
    }
    match mode {
        MODE_PICK_EVEN => {
            downsample_rows_u8_v4::<MODE_PICK_EVEN>(output, output_stride, rows, source, scale_y)
        }
        MODE_BLEND_VERTICAL => downsample_rows_u8_v4::<MODE_BLEND_VERTICAL>(
            output,
            output_stride,
            rows,
            source,
            scale_y,
        ),
        _ => downsample_rows_u8_v4::<MODE_BLEND_BOX>(output, output_stride, rows, source, scale_y),
    }
}
