// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AVX-512 8-bit luma downsample kernels for Wiener NS chroma loop restoration.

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

#[inline(always)]
fn downsample_byte_band<S: fearless_simd::Simd, const MODE: u8, const CLIP: bool>(
    simd: S,
    output: &mut [u16],
    stride: usize,
    rows: &[&[u8]],
    scale: usize,
    clipped: Option<super::ClippedLumaBounds>,
) -> Option<()> {
    use fearless_simd::{prelude::*, u8x32, u8x64, u16x32};
    let mixed = {
        #[inline(always)]
        |a: u8x64<S>, b: u8x64<S>| {
            let mask = u16x32::splat(simd, 255);
            let x = a.bitcast::<u16x32<S>>();
            let y = b.bitcast::<u16x32<S>>();
            let even = x & mask;
            if MODE == MODE_PICK_EVEN {
                return even;
            }
            let both = even + (y & mask);
            if MODE == MODE_BLEND_VERTICAL {
                both >> 1
            } else {
                (both + (x >> 8) + (y >> 8)) >> 2
            }
        }
    };
    let span = stride * 2;
    let (low, high) = if CLIP && let Some(bounds) = clipped {
        bounds.row_range().ok()?
    } else {
        (0, usize::MAX)
    };
    for (r, out) in output.chunks_exact_mut(stride).enumerate() {
        let idx = (r * scale).clamp(low, high);
        let top = rows.get(idx)?.get(..span)?;
        let bot = if MODE != MODE_PICK_EVEN {
            rows.get(idx + 1)?.get(..span)?
        } else {
            top
        };
        if stride <= 32 {
            let load = {
                #[inline(always)]
                |row: &[u8]| {
                    simd.combine_u8x32(
                        u8x32::from_slice(simd, &row[..32]),
                        u8x32::from_slice(simd, &row[span - 32..]),
                    )
                }
            };
            let (low, high) = mixed(load(top), load(bot)).split();
            low.store_slice(&mut out[..16]);
            high.store_slice(&mut out[stride - 16..]);
        } else {
            for at in [0, stride - 32] {
                let read = {
                    #[inline(always)]
                    |row: &[u8]| u8x64::from_slice(simd, &row[at * 2..at * 2 + 64])
                };
                mixed(read(top), read(bot)).store_slice(&mut out[at..at + 32]);
            }
        }
        if CLIP && let Some(bounds) = clipped {
            super::extend_clipped::<_, _, MODE>(simd, out, top, bot, bounds).ok()?;
        }
    }
    Some(())
}

#[inline(never)]
pub(super) fn downsample_band(
    simd: fearless_simd::Avx512,
    mode: u8,
    out: &mut [u16],
    stride: usize,
    rows: &[&[u8]],
    scale: usize,
    clipped: Option<super::ClippedLumaBounds>,
) -> bool {
    macro_rules! run {
        ($edge:literal) => {
            splot_core::in_scope!(
                simd,
                match mode {
                    MODE_PICK_EVEN => downsample_byte_band::<_, MODE_PICK_EVEN, $edge>(
                        simd, out, stride, rows, scale, clipped
                    ),
                    MODE_BLEND_VERTICAL => downsample_byte_band::<_, MODE_BLEND_VERTICAL, $edge>(
                        simd, out, stride, rows, scale, clipped
                    ),
                    _ => downsample_byte_band::<_, MODE_BLEND_BOX, $edge>(
                        simd, out, stride, rows, scale, clipped
                    ),
                }
            )
            .is_some()
        };
    }
    if clipped.is_some() {
        run!(true)
    } else {
        run!(false)
    }
}
