// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AVX-512 luma downsampling and tap pairs for Wiener NS chroma loop restoration.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x32, load_u8x64, store_u16x16, store_u16x32};

use super::{
    ChromaOutputSample, MODE_BLEND_BOX, MODE_BLEND_VERTICAL, MODE_COPY, MODE_PICK_EVEN,
    WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS,
    WIENER_NS_PREC_BITS, WienerNsChromaFilter, avx2, five_rows,
};
use crate::ReconSample;
use fearless_simd::{Simd, i16x32, i32x16, prelude::*, u16x16};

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
            super::extend_clipped(simd, out, top, bot, bounds, MODE).ok()?;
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

/// Keep the same four groups of eight samples in every dot product.
/// Each accumulator holds the low or high four outputs of each group.
#[inline(always)]
fn interleave<S: Simd>(simd: S, a: i16x32<S>, b: i16x32<S>) -> [i16x32<S>; 2] {
    let split = |v| {
        let (lo, hi) = simd.split_i16x32(v);
        let (q0, q1) = simd.split_i16x16(lo);
        let (q2, q3) = simd.split_i16x16(hi);
        [q0, q1, q2, q3]
    };
    let join = |[q0, q1, q2, q3]: [_; 4]| {
        simd.combine_i16x16(simd.combine_i16x8(q0, q1), simd.combine_i16x8(q2, q3))
    };
    let a = split(a);
    let b = split(b);
    [
        join(core::array::from_fn(|i| simd.zip_low_i16x8(a[i], b[i]))),
        join(core::array::from_fn(|i| simd.zip_high_i16x8(a[i], b[i]))),
    ]
}

#[inline(always)]
fn pack<S: Simd>(simd: S, [a, b]: [i32x16<S>; 2], max_sample: u16) -> [u16x16<S>; 2] {
    let (a0, a1) = simd.split_i32x16(a >> WIENER_NS_PREC_BITS);
    let (b0, b1) = simd.split_i32x16(b >> WIENER_NS_PREC_BITS);
    let part = {
        #[inline(always)]
        |x, y| {
            let (x0, x1) = simd.split_i32x8(x);
            let (y0, y1) = simd.split_i32x8(y);
            simd.combine_i16x8(
                simd.saturating_narrow_i32x4(x0, y0),
                simd.saturating_narrow_i32x4(x1, y1),
            )
            .clamp(0, max_sample as i16)
            .bitcast()
        }
    };
    [part(a0, b0), part(a1, b1)]
}

#[inline]
pub(super) fn fits_narrow(width: usize, height: usize) -> bool {
    (9..16).contains(&width) && height >= 2 || width == 8 && height >= 4
}

/// Use 32 outputs when both group sizes cover the same padded width.
/// Otherwise pack two rows of 16, overlapping the final pair on odd heights.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn wide<S: Simd, T: ReconSample, O: ChromaOutputSample>(
    simd: S,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> bool {
    let width = params.width;
    debug_assert!(width >= 16 && params.height >= 2);
    if width >= 32 && width.next_multiple_of(32) == width.next_multiple_of(16) {
        filter::<_, _, _, 36, false, 1>(simd, output, params, chroma, luma, max_sample)
    } else {
        filter::<_, _, _, 20, false, 1>(simd, output, params, chroma, luma, max_sample)
    }
    .is_some()
}

/// Stack four rows of eight or two rows of overlapping eight-sample spans.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn narrow<S: Simd, T: ReconSample, O: ChromaOutputSample>(
    simd: S,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> bool {
    debug_assert!(fits_narrow(params.width, params.height));
    if params.width == 8 {
        filter::<_, _, _, 12, true, 2>(simd, output, params, chroma, luma, max_sample)
    } else {
        filter::<_, _, _, 12, false, 2>(simd, output, params, chroma, luma, max_sample)
    }
    .is_some()
}

#[inline(always)]
fn group<'a, T, const N: usize>(rows: &[&'a [T]], x: usize) -> Option<[&'a [T; N]; 6]> {
    let [row0, row1, row2, row3, row4] = five_rows(rows, x)?;
    let row5 = if N <= 20 {
        rows.get(5)?.get(x..)?.first_chunk()?
    } else {
        row4
    };
    Some([row0, row1, row2, row3, row4, row5])
}

#[inline(always)]
fn tap<S: Simd, T: ReconSample, const REACH: usize, const FOUR_ROWS: bool, const WINDOWS: usize>(
    simd: S,
    src: &[[&[T; REACH]; 6]; WINDOWS],
    dy: isize,
    dx: isize,
) -> Option<i16x32<S>> {
    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let (row, col) = (R.wrapping_add_signed(dy), R.wrapping_add_signed(dx));
    if WINDOWS == 2 {
        let read = {
            #[inline(always)]
            |i: usize, j: usize| {
                let a = *src[i][j][col..].first_chunk::<8>()?;
                let b = if FOUR_ROWS {
                    *src[i][j + 1][col..].first_chunk::<8>()?
                } else {
                    *src[1][j][col..].first_chunk::<8>()?
                };
                Some(T::lanes(simd, [a, b].as_flattened().try_into().ok()?))
            }
        };
        let lo = read(0, row)?;
        let hi = if FOUR_ROWS {
            read(1, row)?
        } else {
            read(0, row + 1)?
        };
        return Some(lo.combine(hi).cast_signed());
    }
    let src = &src[0];
    let lo = T::lanes(simd, src[row][col..].first_chunk()?);
    let hi = if REACH == 20 {
        &src[row + 1][col..]
    } else {
        &src[row][col + 16..]
    };
    Some(lo.combine(T::lanes(simd, hi.first_chunk()?)).cast_signed())
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn filter<
    S: Simd,
    T: ReconSample,
    O: ChromaOutputSample,
    const REACH: usize,
    const FOUR_ROWS: bool,
    const WINDOWS: usize,
>(
    simd: S,
    output: &mut [O],
    params: &WienerNsChromaFilter<'_>,
    chroma: &[&[T]],
    luma: &[&[u16]],
    max_sample: u16,
) -> Option<()> {
    let step = if REACH == 12 {
        params.width
    } else {
        REACH - 2 * WIENER_NS_CHROMA_TAP_RADIUS
    };
    let pairs = avx2::broadcast_pairs(simd, params.coeffs, |word| {
        i32x16::splat(simd, word).bitcast::<i16x32<S>>()
    })?;
    let width = params.width;
    let down = if FOUR_ROWS {
        3
    } else {
        usize::from(step <= 16)
    };
    let pitch = if FOUR_ROWS {
        2 * params.output_stride
    } else if step <= 16 {
        params.output_stride
    } else {
        16
    };
    for y in (0..params.height).step_by(1 + down) {
        let r = y.min(params.height - 1 - down);
        let row = output
            .get_mut(r * params.output_stride..)?
            .get_mut(..down * params.output_stride + width)?;
        let mut x = 0;
        while x < width {
            if WINDOWS == 1 {
                x = x.min(width.checked_sub(step)?);
            }
            let mut src = [group::<_, REACH>(&chroma[r..], x)?; WINDOWS];
            let mut ys = if pairs.luma_pairs == 0 {
                [[&[0; REACH]; 6]; WINDOWS]
            } else {
                [group::<_, REACH>(&luma[r..], x)?; WINDOWS]
            };
            if WINDOWS == 2 {
                let (r2, x2) = if FOUR_ROWS {
                    (r + 2, 0)
                } else {
                    (r, width - 8)
                };
                src[1] = group::<_, REACH>(&chroma[r2..], x2)?;
                if pairs.luma_pairs != 0 {
                    ys[1] = group::<_, REACH>(&luma[r2..], x2)?;
                }
            }
            let mut sum = [i32x16::splat(simd, 1 << (WIENER_NS_PREC_BITS - 1)); 2];
            let mut add = {
                #[inline(always)]
                |a: i16x32<S>, b, weight| {
                    let [lo, hi] = interleave(simd, a, b);
                    sum[0] += simd.pairwise_dot_product_i16x32(lo, weight);
                    sum[1] += simd.pairwise_dot_product_i16x32(hi, weight);
                }
            };
            add(
                tap::<_, _, _, FOUR_ROWS, _>(simd, &src, 0, 0)?,
                tap::<_, _, _, FOUR_ROWS, _>(simd, &ys, 0, 0)?,
                pairs.center,
            );
            let both = {
                #[inline(always)]
                |(dy, dx, _): (isize, isize, usize)| {
                    Some(
                        tap::<_, _, _, FOUR_ROWS, _>(simd, &src, dy, dx)?
                            + tap::<_, _, _, FOUR_ROWS, _>(simd, &src, -dy, -dx)?,
                    )
                }
            };
            for (&[a, b], &weight) in WIENER_NS_CONFIG_UV_PAIRS
                .as_chunks()
                .0
                .iter()
                .zip(&pairs.weights)
            {
                add(both(a)?, both(b)?, weight);
            }
            let mut add_luma = {
                #[inline(always)]
                |j: usize| {
                    let [(ay, ax, _), (by, bx, _)] = WIENER_NS_CONFIG_UV.as_chunks().0[j];
                    add(
                        tap::<_, _, _, FOUR_ROWS, _>(simd, &ys, ay, ax)?,
                        tap::<_, _, _, FOUR_ROWS, _>(simd, &ys, by, bx)?,
                        pairs.weights[3 + j],
                    );
                    Some(())
                }
            };
            if pairs.luma_pairs != 0 {
                for j in 0..2 {
                    add_luma(j)?;
                }
            }
            if pairs.luma_pairs == 6 {
                for j in 2..6 {
                    add_luma(j)?;
                }
            }
            for (k, value) in pack(simd, sum, max_sample).into_iter().enumerate() {
                if REACH == 12 {
                    let (first, last) = simd.split_u16x16(value);
                    let other = if FOUR_ROWS {
                        params.output_stride
                    } else {
                        width - 8
                    };
                    O::write_lanes8(simd, row[k * pitch..].first_chunk_mut()?, first.into());
                    O::write_lanes8(
                        simd,
                        row[k * pitch + other..].first_chunk_mut()?,
                        last.into(),
                    );
                } else {
                    crate::wienerns_filter::LumaSimdOutput::store16(
                        simd,
                        value.into(),
                        row[x + k * pitch..].first_chunk_mut()?,
                    );
                }
            }
            if WINDOWS == 2 {
                break;
            }
            x += step;
        }
    }
    Some(())
}
