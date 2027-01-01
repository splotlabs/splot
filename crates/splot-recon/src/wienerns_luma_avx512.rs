// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 512-bit `x86-64-v4` AVX-512 kernels for AV2 § 7.20.3 (`docs/spec/av2/v1.0.0/sections/07_decoding_process.md`) luma Wiener-NS restoration
//! (64-pixel 8-bit `vpmaddubsw` and 32-pixel 10/12-bit `vpmaddwd`).

use core::arch::x86_64::*;

use crate::avx512_v4::{
    load_u8x16, load_u8x32, load_u8x64, load_u16x32, store_u8x64, store_u16x32,
};
use crate::lr_madd::{Classes, LaneClass};

use super::eight_bit::{EightBitLuma, GROUP_ROWS, STAGE_STRIDE, UNITS, UnitWeights};
use super::{FlatChunks, LumaSubclassLayout, WIENER_NS_CONFIG_Y_PAIRS, WIENER_NS_LUMA_TAP_RADIUS};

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

const LANES_U16: usize = 32;
const REACH_U16: usize = LANES_U16 + 2 * WIENER_NS_LUMA_TAP_RADIUS;
const LUMA_PAIRS: usize = 8;
type WeightsU16 = [[__m512i; 2]; LUMA_PAIRS + 1];

#[inline]
fn pair_i32(class: &LaneClass, pair: usize) -> i32 {
    i32::from(class.0[2 * pair] as u16) | (i32::from(class.0[2 * pair + 1] as u16) << 16)
}

#[inline]
fn center_i32(class: &LaneClass) -> i32 {
    i32::from(class.1 as u16) | (1 << 22)
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fill_uniform_weights_u16(out: &mut WeightsU16, class: &LaneClass) {
    for (p, slot) in out[..LUMA_PAIRS].iter_mut().enumerate() {
        let v = _mm512_set1_epi32(pair_i32(class, p));
        *slot = [v, v];
    }
    let c = _mm512_set1_epi32(center_i32(class));
    out[LUMA_PAIRS] = [c, c];
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fill_mixed_weights_u16(out: &mut WeightsU16, cells: [&LaneClass; 8]) {
    let perm = _mm512_setr_epi32(0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3);
    let pack = |a: i32, b: i32, c: i32, d: i32| {
        _mm512_permutexvar_epi32(perm, _mm512_castsi128_si512(_mm_setr_epi32(a, b, c, d)))
    };
    for (p, slot) in out[..LUMA_PAIRS].iter_mut().enumerate() {
        *slot = [
            pack(
                pair_i32(cells[0], p),
                pair_i32(cells[2], p),
                pair_i32(cells[4], p),
                pair_i32(cells[6], p),
            ),
            pack(
                pair_i32(cells[1], p),
                pair_i32(cells[3], p),
                pair_i32(cells[5], p),
                pair_i32(cells[7], p),
            ),
        ];
    }
    out[LUMA_PAIRS] = [
        pack(
            center_i32(cells[0]),
            center_i32(cells[2]),
            center_i32(cells[4]),
            center_i32(cells[6]),
        ),
        pack(
            center_i32(cells[1]),
            center_i32(cells[3]),
            center_i32(cells[5]),
            center_i32(cells[7]),
        ),
    ];
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u16_off(row: &[u16; REACH_U16], col: usize) -> __m512i {
    let col = col.min(2 * WIENER_NS_LUMA_TAP_RADIUS);
    match row.get(col..).and_then(<[u16]>::first_chunk::<LANES_U16>) {
        Some(chunk) => load_u16x32(chunk),
        None => _mm512_setzero_si512(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_u16_row_v4(
    rows: &[&[u16; REACH_U16]; 9],
    weights: &WeightsU16,
    max_sample: u16,
) -> __m512i {
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    let term = |(dy, dx, _): (isize, isize, usize)| {
        let r_pos = R.wrapping_add_signed(dy).min(8);
        let r_neg = R.wrapping_add_signed(-dy).min(8);
        _mm512_add_epi16(
            load_u16_off(rows[r_pos], R.wrapping_add_signed(dx)),
            load_u16_off(rows[r_neg], R.wrapping_add_signed(-dx)),
        )
    };
    let mut lo = _mm512_setzero_si512();
    let mut hi = _mm512_setzero_si512();
    let mut accum = |a: __m512i, b: __m512i, [w_lo, w_hi]: [__m512i; 2]| {
        lo = _mm512_add_epi32(lo, _mm512_madd_epi16(_mm512_unpacklo_epi16(a, b), w_lo));
        hi = _mm512_add_epi32(hi, _mm512_madd_epi16(_mm512_unpackhi_epi16(a, b), w_hi));
    };
    let (tap_pairs, _) = WIENER_NS_CONFIG_Y_PAIRS.as_chunks::<2>();
    for (&[t0, t1], &wp) in tap_pairs[..7].iter().zip(&weights[..7]) {
        accum(term(t0), term(t1), wp);
    }
    accum(
        load_u16_off(rows[R], R),
        _mm512_set1_epi16(1),
        weights[LUMA_PAIRS],
    );
    let w7 = weights[7];
    let mask7 = _mm512_or_si512(w7[0], w7[1]);
    if _mm512_test_epi64_mask(mask7, mask7) != 0
        && let Some(&[t0, t1]) = tap_pairs.get(7)
    {
        accum(term(t0), term(t1), w7);
    }
    _mm512_min_epu16(
        _mm512_packus_epi32(_mm512_srai_epi32::<7>(lo), _mm512_srai_epi32::<7>(hi)),
        _mm512_set1_epi16(max_sample as i16),
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn filter_luma_u16_run_v4(
    window: &[&[u16]],
    rows: usize,
    (x, end): (usize, usize),
    classes: Classes<'_>,
    (output, stride): (&mut [u16], usize),
    max_sample: u16,
) -> bool {
    const MAX_ROWS: usize = 16;
    let span = end.saturating_sub(x) & !15;
    if span < LANES_U16 || rows == 0 {
        return false;
    }
    let need = rows + 2 * WIENER_NS_LUMA_TAP_RADIUS;
    let reach = span + 2 * WIENER_NS_LUMA_TAP_RADIUS;
    let Some(first) = window.first().and_then(|row| row.get(x..x + reach)) else {
        return false;
    };
    if need > MAX_ROWS || window.len() < need {
        return false;
    }
    let mut source = [first; MAX_ROWS];
    for (slot, row) in source.iter_mut().zip(window).take(need) {
        let Some(row) = row.get(x..x + reach) else {
            return false;
        };
        *slot = row;
    }
    let mut targets: [&mut [u16]; MAX_ROWS] = Default::default();
    let mut rest = output;
    for (r, slot) in targets.iter_mut().enumerate().take(rows) {
        let skip = if r == 0 {
            Some(x)
        } else {
            stride.checked_sub(span)
        };
        let Some(after) = skip
            .and_then(|skip| rest.get_mut(skip..))
            .filter(|after| after.len() >= span)
        else {
            return false;
        };
        (*slot, rest) = after.split_at_mut(span);
    }
    let mut weights: WeightsU16 = [[_mm512_setzero_si512(); 2]; LUMA_PAIRS + 1];
    let is_uniform = match classes {
        Classes::Uniform(class) => {
            fill_uniform_weights_u16(&mut weights, class);
            true
        }
        Classes::Cells { .. } => false,
    };
    let mut col = 0;
    loop {
        let at = col.min(span - LANES_U16);
        if !is_uniform {
            match classes {
                Classes::Cells { cells, table } => {
                    let Some(ids) = cells.get(at / 4..).and_then(<[u8]>::first_chunk::<8>) else {
                        return false;
                    };
                    let Some(first_cls) = table.first() else {
                        return false;
                    };
                    let mut group_cells = [first_cls; 8];
                    for (dst, &id) in group_cells.iter_mut().zip(ids) {
                        let Some(cls) = table.get(usize::from(id) % table.len()) else {
                            return false;
                        };
                        *dst = cls;
                    }
                    fill_mixed_weights_u16(&mut weights, group_cells);
                }
                Classes::Uniform(_) => return false,
            }
        }
        let Some(head) = first.get(at..).and_then(<[u16]>::first_chunk::<REACH_U16>) else {
            return false;
        };
        let mut group = [head; MAX_ROWS];
        for (slot, row) in group.iter_mut().zip(&source).take(need) {
            let Some(chunk) = row.get(at..).and_then(<[u16]>::first_chunk::<REACH_U16>) else {
                return false;
            };
            *slot = chunk;
        }
        for (r, target) in targets.iter_mut().enumerate().take(rows) {
            let Some(row_win) = group
                .get(r..)
                .and_then(<[&[u16; REACH_U16]]>::first_chunk::<9>)
            else {
                return false;
            };
            let Some(dst) = target
                .get_mut(at..)
                .and_then(<[u16]>::first_chunk_mut::<LANES_U16>)
            else {
                return false;
            };
            store_u16x32(dst, filter_u16_row_v4(row_win, &weights, max_sample));
        }
        if at + LANES_U16 >= span {
            break;
        }
        col += LANES_U16;
    }
    true
}
