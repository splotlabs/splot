// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 512-bit `x86-64-v4` AVX-512 64-pixel 8-bit `vpmaddubsw` kernel for AV2 § 7.20.3 (`docs/spec/av2/v1.0.0/sections/07_decoding_process.md`) luma Wiener-NS restoration.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x16, load_u8x32, load_u8x64, store_u8x64};

use super::eight_bit::{EightBitLuma, GROUP_ROWS, STAGE_STRIDE, UNITS, UnitWeights};
use super::{FlatChunks, LumaSubclassLayout, WIENER_NS_LUMA_TAP_RADIUS};

const LANES_U8: usize = 64;
const REACH_U8: usize = LANES_U8 + 2 * WIENER_NS_LUMA_TAP_RADIUS;
const PAIR_UNITS: usize = 10;
const INTERLEAVED: usize = UNITS - PAIR_UNITS;
type StagedRow = [u8; STAGE_STRIDE];

#[derive(Clone, Copy)]
struct WeightsU8 {
    pairs: [__m512i; PAIR_UNITS],
    low: [__m512i; INTERLEAVED],
    high: [__m512i; INTERLEAVED],
}

impl WeightsU8 {
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn zeroed() -> Self {
        let z = _mm512_setzero_si512();
        Self {
            pairs: [z; PAIR_UNITS],
            low: [z; INTERLEAVED],
            high: [z; INTERLEAVED],
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn at64<const O: usize>(row: &StagedRow, x: usize) -> __m512i {
    match row.get(x + O..).and_then(<[u8]>::first_chunk::<LANES_U8>) {
        Some(chunk) => load_u8x64(chunk),
        None => _mm512_setzero_si512(),
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fill_uniform_weights_u8(out: &mut WeightsU8, weights: &UnitWeights) {
    let splat =
        |pair: [i8; 2]| _mm512_set1_epi16(i16::from_le_bytes([pair[0] as u8, pair[1] as u8]));
    for (dst, &pair) in out.pairs.iter_mut().zip(&weights[..PAIR_UNITS]) {
        *dst = splat(pair);
    }
    for (i, &pair) in weights[PAIR_UNITS..].iter().enumerate() {
        let v = splat(pair);
        out.low[i] = v;
        out.high[i] = v;
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fill_mixed_weights_u8(out: &mut WeightsU8, tables: &[[u8; 32]; UNITS], cells: &[u8; 16]) {
    let classes = _mm512_cvtepu8_epi32(load_u8x16(cells));
    let idx_lo = _mm512_shuffle_epi32::<0x50>(classes);
    let idx_hi = _mm512_shuffle_epi32::<0xfa>(classes);
    let table_of = |table: &[u8; 32]| {
        let t16 = _mm512_cvtepu16_epi32(load_u8x32(table));
        _mm512_or_si512(t16, _mm512_slli_epi32::<16>(t16))
    };
    for (dst, table) in out.pairs.iter_mut().zip(&tables[..PAIR_UNITS]) {
        *dst = _mm512_permutexvar_epi32(classes, table_of(table));
    }
    for (i, table) in tables[PAIR_UNITS..].iter().enumerate() {
        let tbl = table_of(table);
        out.low[i] = _mm512_permutexvar_epi32(idx_lo, tbl);
        out.high[i] = _mm512_permutexvar_epi32(idx_hi, tbl);
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_row_u8_v4(rows: &[StagedRow; 9], x: usize, w: &WeightsU8) -> __m512i {
    let x = x.min(STAGE_STRIDE - REACH_U8);
    macro_rules! ld {
        ($row:literal, $col:literal) => {
            at64::<$col>(&rows[$row], x)
        };
    }
    let madd = |bytes: __m512i, weights: __m512i| _mm512_maddubs_epi16(bytes, weights);
    let add = |a: __m512i, b: __m512i| _mm512_add_epi16(a, b);
    let interleaved = |a: __m512i, b: __m512i, unit: usize| {
        (
            madd(_mm512_unpacklo_epi8(a, b), w.low[unit]),
            madd(_mm512_unpackhi_epi8(a, b), w.high[unit]),
        )
    };
    let finish = |bias: i16, even: __m512i, odd: __m512i, parts: &[(__m512i, __m512i)]| {
        let (mut low, mut high) = (
            add(_mm512_set1_epi16(bias), _mm512_unpacklo_epi16(even, odd)),
            add(_mm512_set1_epi16(bias), _mm512_unpackhi_epi16(even, odd)),
        );
        for &(l, h) in parts {
            low = add(low, l);
            high = add(high, h);
        }
        (low, high)
    };

    let even = add(
        add(madd(ld!(2, 3), w.pairs[0]), madd(ld!(3, 2), w.pairs[1])),
        add(madd(ld!(3, 4), w.pairs[2]), madd(ld!(4, 0), w.pairs[3])),
    );
    let even = add(even, madd(ld!(4, 3), w.pairs[4]));
    let odd = add(
        add(madd(ld!(2, 4), w.pairs[0]), madd(ld!(3, 3), w.pairs[1])),
        add(madd(ld!(3, 5), w.pairs[2]), madd(ld!(4, 1), w.pairs[3])),
    );
    let odd = add(odd, madd(ld!(4, 4), w.pairs[4]));
    let upper = finish(
        (0x8000u16 + 64) as i16,
        even,
        odd,
        &[
            interleaved(ld!(0, 4), ld!(1, 4), 0),
            interleaved(ld!(1, 1), ld!(1, 7), 1),
            interleaved(ld!(2, 5), ld!(3, 6), 2),
            interleaved(ld!(4, 2), ld!(4, 6), 3),
        ],
    );

    let even = add(
        add(madd(ld!(6, 4), w.pairs[5]), madd(ld!(5, 3), w.pairs[6])),
        add(madd(ld!(5, 5), w.pairs[7]), madd(ld!(4, 7), w.pairs[8])),
    );
    let even = add(even, madd(ld!(4, 4), w.pairs[9]));
    let odd = add(
        add(madd(ld!(6, 5), w.pairs[5]), madd(ld!(5, 4), w.pairs[6])),
        add(madd(ld!(5, 6), w.pairs[7]), madd(ld!(4, 8), w.pairs[8])),
    );
    let odd = add(odd, madd(ld!(4, 5), w.pairs[9]));
    let lower = finish(
        i16::MAX,
        even,
        odd,
        &[
            interleaved(ld!(8, 4), ld!(7, 4), 0),
            interleaved(ld!(7, 7), ld!(7, 1), 1),
            interleaved(ld!(6, 3), ld!(5, 2), 2),
        ],
    );

    let center = ld!(4, 4);
    let zero = _mm512_setzero_si512();
    let bias = _mm512_set1_epi16(i16::MIN);
    let value = |u: __m512i, l: __m512i, c: __m512i| {
        let average = _mm512_avg_epu16(u, l);
        add(_mm512_srai_epi16::<6>(_mm512_xor_si512(average, bias)), c)
    };
    _mm512_packus_epi16(
        value(upper.0, lower.0, _mm512_unpacklo_epi8(center, zero)),
        value(upper.1, lower.1, _mm512_unpackhi_epi8(center, zero)),
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn filter_cell_rows_u8_v4(
    luma: &EightBitLuma,
    output: &mut [u8],
    output_stride: usize,
    (first, end, origin): (usize, usize, usize),
    width: usize,
    layout: LumaSubclassLayout<'_>,
    flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
) -> usize {
    let Some(group) = luma
        .staged
        .get(first..)
        .and_then(<[StagedRow]>::first_chunk::<GROUP_ROWS>)
    else {
        return 0;
    };
    let mut x = 0;
    let mut held_cells: Option<[u8; 16]> = None;
    let mut weights = WeightsU8::zeroed();
    while x + LANES_U8 <= width && x + REACH_U8 <= STAGE_STRIDE {
        if let (Some(v0), Some(v1)) = (flat.chunk_value(x / 32), flat.chunk_value(x / 32 + 1)) {
            let b0 = _mm256_set1_epi8(u8::try_from(v0).unwrap_or(u8::MAX) as i8);
            let b1 = _mm256_set1_epi8(u8::try_from(v1).unwrap_or(u8::MAX) as i8);
            let combined = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(b0), b1);
            for r in first..end {
                let Some(dst) = output
                    .get_mut((r - origin) * output_stride + x..)
                    .and_then(<[u8]>::first_chunk_mut::<LANES_U8>)
                else {
                    return x;
                };
                store_u8x64(dst, combined);
            }
            x += LANES_U8;
            continue;
        }
        let cells = match layout {
            LumaSubclassLayout::Uniform => &[0; 16],
            LumaSubclassLayout::Cells { values, cols } => match values
                .get((first / 4) * cols + x / 4..)
                .and_then(<[u8]>::first_chunk::<16>)
            {
                Some(cells) => cells,
                None => break,
            },
        };
        if held_cells != Some(*cells) {
            if *cells == [cells[0]; 16] {
                let Some(class) = luma.classes.get(usize::from(cells[0])) else {
                    break;
                };
                fill_uniform_weights_u8(&mut weights, class);
            } else {
                fill_mixed_weights_u8(&mut weights, &luma.tables, cells);
            }
            held_cells = Some(*cells);
        }
        for r in first..end {
            let Some(rows) = group
                .get(r - first..)
                .and_then(<[StagedRow]>::first_chunk::<9>)
            else {
                return x;
            };
            let Some(target) = output
                .get_mut((r - origin) * output_stride + x..)
                .and_then(<[u8]>::first_chunk_mut::<LANES_U8>)
            else {
                return x;
            };
            store_u8x64(target, filter_row_u8_v4(rows, x, &weights));
        }
        x += LANES_U8;
    }
    x
}
