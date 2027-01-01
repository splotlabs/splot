// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit § 7.20.3 luma Wiener NS filtering in byte lanes.

use super::{FlatChunks, LumaSubclassLayout, WIENER_NS_LUMA_COEFFS, WIENER_NS_LUMA_TAP_RADIUS};
use splot_core::simd::SimdBackend;

pub(super) const UNITS: usize = 14;
const LANES: usize = 32;
const MAX_CLASSES: usize = 16;
pub(crate) const STAGE_STRIDE: usize = 3 * 512 / 2 + 2 * WIENER_NS_LUMA_TAP_RADIUS;
pub(super) const GROUP_ROWS: usize = 12;

#[derive(Clone, Copy)]
enum Weight {
    Coeff(usize),
    UpperCenter,
    LowerCenter,
}

use Weight::{Coeff, LowerCenter, UpperCenter};

const UNIT_WEIGHTS: [[Weight; 2]; UNITS] = [
    [Coeff(6), Coeff(2)],
    [Coeff(8), Coeff(4)],
    [Coeff(0), Coeff(5)],
    [Coeff(13), Coeff(11)],
    [Coeff(1), UpperCenter],
    [Coeff(2), Coeff(6)],
    [Coeff(5), Coeff(0)],
    [Coeff(4), Coeff(8)],
    [Coeff(11), Coeff(13)],
    [LowerCenter, Coeff(1)],
    [Coeff(12), Coeff(10)],
    [Coeff(14), Coeff(15)],
    [Coeff(7), Coeff(9)],
    [Coeff(3), Coeff(3)],
];

pub(super) type UnitWeights = [[i8; 2]; UNITS];

pub(super) fn unit_weights(coeffs: &[i16; WIENER_NS_LUMA_COEFFS]) -> Option<UnitWeights> {
    let coeffs = coeffs.map(i32::from);
    let (positive, negative) = coeffs
        .iter()
        .chain([&coeffs[3]])
        .fold((0, 0), |(p, n), &c| (p + c.max(0), n - c.min(0)));
    if positive.max(negative) > 128 {
        return None;
    }
    let upper = negative - positive;
    let lower = upper + 2 * coeffs[3];
    let mut weights = [[0i8; 2]; UNITS];
    for (slot, pair) in weights.iter_mut().zip(UNIT_WEIGHTS) {
        let values = pair.map(|weight| match weight {
            Coeff(j) => coeffs[j],
            UpperCenter => upper,
            LowerCenter => lower,
        });
        *slot = [i8::try_from(values[0]).ok()?, i8::try_from(values[1]).ok()?];
    }
    Some(weights)
}

#[derive(Debug, Default)]
pub(crate) struct EightBitLuma {
    pub(super) staged: Vec<[u8; STAGE_STRIDE]>,
    pub(super) classes: Vec<UnitWeights>,
    prepared: Vec<[i16; WIENER_NS_LUMA_COEFFS]>,
    pub(super) tables: [[u8; 2 * MAX_CLASSES]; UNITS],
}

impl EightBitLuma {
    pub(super) fn stage<'r, T: crate::ReconSample>(
        &mut self,
        backend: SimdBackend,
        rows: impl Fn(usize) -> Option<&'r [T]>,
        width: usize,
        height: usize,
    ) -> bool {
        let padded_width = width + 2 * WIENER_NS_LUMA_TAP_RADIUS;
        let padded_rows = height + 2 * WIENER_NS_LUMA_TAP_RADIUS;
        let len = padded_rows + GROUP_ROWS;
        let additional = len.saturating_sub(self.staged.len());
        if padded_width > STAGE_STRIDE || self.staged.try_reserve(additional).is_err() {
            return false;
        }
        if additional != 0 {
            self.staged.resize(len, [0; STAGE_STRIDE]);
        }
        let dst = &mut self.staged[..padded_rows];
        if T::u8_slice(&[]).is_some() {
            fn copy_rows<'r, T: crate::ReconSample, const N: usize>(
                dst: &mut [[u8; STAGE_STRIDE]],
                rows: impl Fn(usize) -> Option<&'r [T]>,
                width: usize,
            ) -> bool {
                let len = if N == 0 { width } else { N };
                for (i, out) in dst.iter_mut().enumerate() {
                    let Some(row) = rows(i).and_then(T::u8_slice).and_then(|r| r.get(..len)) else {
                        return false;
                    };
                    out[..len].copy_from_slice(row); // splot-copy-ok: padded row into byte-lane scratch
                }
                true
            }
            return match padded_width {
                40 => copy_rows::<T, 40>(dst, rows, padded_width),
                72 => copy_rows::<T, 72>(dst, rows, padded_width),
                136 => copy_rows::<T, 136>(dst, rows, padded_width),
                _ => copy_rows::<T, 0>(dst, rows, padded_width),
            };
        }
        splot_core::with_simd!(backend, simd => {
            dst.iter_mut().enumerate().all(|(index, staged)| {
                rows(index)
                    .and_then(|row| row.get(..padded_width))
                    .and_then(T::u16_slice)
                    .is_some_and(|row| narrow_row_lanes(simd, &mut staged[..padded_width], row))
            })
        })
    }

    pub(super) fn prepare(
        &mut self,
        backend: SimdBackend,
        width: usize,
        coeffs_by_class: &[[i16; WIENER_NS_LUMA_COEFFS]],
    ) -> bool {
        if packed_token(backend).is_none() || width < LANES || coeffs_by_class.len() > MAX_CLASSES {
            return false;
        }
        if self.prepared == coeffs_by_class {
            return !self.classes.is_empty();
        }
        self.prepared.clear();
        self.prepared.extend_from_slice(coeffs_by_class); // splot-copy-ok: weight-cache key, not samples
        self.classes.clear();
        for coeffs in coeffs_by_class {
            let Some(weights) = unit_weights(coeffs) else {
                self.classes.clear();
                return false;
            };
            self.classes.push(weights);
        }
        for (class, weights) in self.classes.iter().enumerate() {
            for (unit, pair) in weights.iter().enumerate() {
                let [first, second] = pair.map(|w| w as u8);
                self.tables[unit][2 * class] = first;
                self.tables[unit][2 * class + 1] = second;
            }
        }
        true
    }

    pub(super) fn filter_cell_rows<O: ByteLaneOutput>(
        &self,
        backend: SimdBackend,
        output: &mut [O],
        output_stride: usize,
        (first, end, origin): (usize, usize, usize),
        width: usize,
        layout: LumaSubclassLayout<'_>,
        flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
    ) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            if let Some(v4) = backend.avx512_v4()
                && width >= 64
                && let Some(out_u8) = O::as_u8_slice_mut(output)
            {
                return crate::avx512_v4::wiener_luma_u8_rows(
                    v4,
                    self,
                    out_u8,
                    output_stride,
                    (first, end, origin),
                    width,
                    layout,
                    flat,
                );
            }
            if let Some(token) = packed_token(backend) {
                return packed_rows(
                    token,
                    self,
                    output,
                    output_stride,
                    (first, end, origin),
                    width,
                    layout,
                    flat,
                );
            }
            0
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (
                self,
                backend,
                output,
                output_stride,
                first,
                end,
                origin,
                width,
                layout,
                flat,
            );
            0
        }
    }
}

#[cfg(target_arch = "x86_64")]
type PackedToken = fearless_simd::Avx2;
#[cfg(not(target_arch = "x86_64"))]
type PackedToken = core::convert::Infallible;

#[cfg(target_arch = "x86_64")]
use avx2::filter_cell_rows as packed_rows;

fn packed_token(backend: SimdBackend) -> Option<PackedToken> {
    #[cfg(target_arch = "x86_64")]
    {
        backend.avx2_token()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = backend;
        None
    }
}

#[inline]
fn narrow_row_lanes<S: fearless_simd::Simd>(simd: S, staged: &mut [u8], row: &[u16]) -> bool {
    use fearless_simd::{prelude::*, u16x16};
    let len = staged.len().min(row.len());
    let (staged, row) = (&mut staged[..len], &row[..len]);
    let narrow = |lanes: &[u16; 32], out: &mut [u8; 32]| {
        let (low, high) = lanes.split_at(16);
        let (low, high) = (
            u16x16::from_slice(simd, low),
            u16x16::from_slice(simd, high),
        );
        low.narrow(high).store_array(out);
        low.max(high)
    };
    let Some(last) = len.checked_sub(32) else {
        let (mut lanes, mut bytes) = ([0; 32], [0; 32]);
        lanes[..len].copy_from_slice(row); // splot-copy-ok: zero-padded chunk of a row under 32 samples
        let peak = narrow(&lanes, &mut bytes);
        staged.copy_from_slice(&bytes[..len]); // splot-copy-ok: narrowed chunk into the staged row
        return peak.reduce_max() <= 255;
    };
    let mut peak = u16x16::splat(simd, 0);
    for chunk in 0..len.div_ceil(32) {
        let at = (32 * chunk).min(last);
        let (Some(lanes), Some(out)) = (
            row.get(at..).and_then(<[u16]>::first_chunk::<32>),
            staged.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<32>),
        ) else {
            return false;
        };
        peak = peak.max(narrow(lanes, out));
    }
    peak.reduce_max() <= 255
}

pub(crate) trait ByteLaneOutput: Copy {
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn as_u8_slice_mut(_: &mut [Self]) -> Option<&mut [u8]> {
        None
    }

    #[cfg(target_arch = "x86_64")]
    fn store16<S: fearless_simd::Simd>(
        simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    );

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store32<S: fearless_simd::Simd>(
        simd: S,
        bytes: fearless_simd::u8x32<S>,
        output: &mut [Self; 32],
    ) {
        let (b0, b1) = simd.split_u8x32(bytes);
        let (out0, out1) = output.split_at_mut(16);
        let (Some(out0), Some(out1)) = (out0.first_chunk_mut::<16>(), out1.first_chunk_mut::<16>())
        else {
            return;
        };
        Self::store16(simd, b0, out0);
        Self::store16(simd, b1, out1);
    }
}

impl ByteLaneOutput for u8 {
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn as_u8_slice_mut(slice: &mut [Self]) -> Option<&mut [u8]> {
        Some(slice)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store16<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    ) {
        use fearless_simd::SimdBase;
        bytes.store_array(output);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store32<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x32<S>,
        output: &mut [Self; 32],
    ) {
        use fearless_simd::SimdBase;
        bytes.store_array(output);
    }
}

impl ByteLaneOutput for u16 {
    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store16<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    ) {
        use fearless_simd::{SimdBase, SimdWiden};
        let (low, high) = bytes.widen();
        let (out_lo, out_hi) = output.split_at_mut(8);
        low.store_slice(out_lo);
        high.store_slice(out_hi);
    }
}

#[cfg(test)]
#[path = "wienerns_luma_u8_tests.rs"]
mod tests;

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use core::arch::x86_64::*;

    use fearless_simd::{Avx2, SimdBase, SimdInto, u8x32};

    use super::{
        ByteLaneOutput, EightBitLuma, FlatChunks, GROUP_ROWS, LANES, LumaSubclassLayout,
        STAGE_STRIDE, UNITS, UnitWeights, WIENER_NS_LUMA_TAP_RADIUS,
    };

    const PAIR_UNITS: usize = 10;
    const REACH: usize = LANES + 2 * WIENER_NS_LUMA_TAP_RADIUS;
    const INTERLEAVED: usize = UNITS - PAIR_UNITS;
    type Row = [u8; STAGE_STRIDE];

    #[derive(Clone, Copy)]
    struct Weights {
        pairs: [__m256i; PAIR_UNITS],
        low: [__m256i; INTERLEAVED],
        high: [__m256i; INTERLEAVED],
    }

    #[inline]
    fn at<const O: usize>(row: &Row, x: usize) -> &[u8; LANES] {
        row.get(x + O..)
            .and_then(<[u8]>::first_chunk::<LANES>)
            .unwrap_or(&[0; LANES])
    }

    fearless_simd::kernel!(
        #[inline(never)]
        fn uniform_weights(t: Avx2, weights: &UnitWeights) -> Weights {
            let _ = t;
            let splat =
                |pair: [i8; 2]| _mm256_set1_epi16(i16::from_le_bytes(pair.map(|w| w as u8)));
            let interleaved: [__m256i; INTERLEAVED] =
                core::array::from_fn(|unit| splat(weights[PAIR_UNITS + unit]));
            Weights {
                pairs: core::array::from_fn(|unit| splat(weights[unit])),
                low: interleaved,
                high: interleaved,
            }
        }
    );

    fearless_simd::kernel!(
        #[inline(never)]
        fn mixed_weights(t: Avx2, tables: &[[u8; 32]; UNITS], cells: &[u8; 8]) -> Weights {
            let classes = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(i64::from_le_bytes(*cells)));
            let patterns = [
                classes,
                _mm256_shuffle_epi32::<0x50>(classes),
                _mm256_shuffle_epi32::<0xfa>(classes),
            ];
            let selectors = patterns.map(|pattern| {
                let odd = _mm256_and_si256(pattern, _mm256_set1_epi32(1));
                let high = _mm256_sub_epi32(_mm256_setzero_si256(), odd);
                let offset = _mm256_and_si256(high, _mm256_set1_epi8(2));
                let bytes = _mm256_setr_epi32(
                    0x0100_0100,
                    0x0504_0504,
                    0x0908_0908,
                    0x0d0c_0d0c,
                    0x0100_0100,
                    0x0504_0504,
                    0x0908_0908,
                    0x0d0c_0d0c,
                );
                (
                    _mm256_srli_epi32::<1>(pattern),
                    _mm256_or_si256(bytes, offset),
                )
            });
            let weights = |unit: usize, set: usize| {
                let table: __m256i = u8x32::load_array_ref(t, &tables[unit]).into();
                let (dwords, bytes) = selectors[set];
                _mm256_shuffle_epi8(_mm256_permutevar8x32_epi32(table, dwords), bytes)
            };
            Weights {
                pairs: core::array::from_fn(|unit| weights(unit, 0)),
                low: core::array::from_fn(|unit| weights(PAIR_UNITS + unit, 1)),
                high: core::array::from_fn(|unit| weights(PAIR_UNITS + unit, 2)),
            }
        }
    );

    fearless_simd::kernel!(
        #[inline]
        fn filter_row(t: Avx2, rows: &[Row; 9], x: usize, w: &Weights) -> __m256i {
            let x = x.min(STAGE_STRIDE - REACH);
            macro_rules! ld {
                ($row:literal, $col:literal) => {
                    __m256i::from(u8x32::load_array_ref(t, at::<$col>(&rows[$row], x)))
                };
            }
            let madd = |bytes: __m256i, weights: __m256i| _mm256_maddubs_epi16(bytes, weights);
            let add = |a: __m256i, b: __m256i| _mm256_add_epi16(a, b);
            let interleaved = |a: __m256i, b: __m256i, unit: usize| {
                (
                    madd(_mm256_unpacklo_epi8(a, b), w.low[unit]),
                    madd(_mm256_unpackhi_epi8(a, b), w.high[unit]),
                )
            };
            let finish = |bias: i16, even: __m256i, odd: __m256i, parts: &[(__m256i, __m256i)]| {
                let (mut low, mut high) = (
                    add(_mm256_set1_epi16(bias), _mm256_unpacklo_epi16(even, odd)),
                    add(_mm256_set1_epi16(bias), _mm256_unpackhi_epi16(even, odd)),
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
            let zero = _mm256_setzero_si256();
            let bias = _mm256_set1_epi16(i16::MIN);
            let value = |upper: __m256i, lower: __m256i, center: __m256i| {
                let average = _mm256_avg_epu16(upper, lower);
                add(
                    _mm256_srai_epi16::<6>(_mm256_xor_si256(average, bias)),
                    center,
                )
            };
            _mm256_packus_epi16(
                value(upper.0, lower.0, _mm256_unpacklo_epi8(center, zero)),
                value(upper.1, lower.1, _mm256_unpackhi_epi8(center, zero)),
            )
        }
    );

    pub(super) fn filter_cell_rows<O: ByteLaneOutput>(
        t: Avx2,
        luma: &EightBitLuma,
        output: &mut [O],
        output_stride: usize,
        (first, end, origin): (usize, usize, usize),
        width: usize,
        layout: LumaSubclassLayout<'_>,
        flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
    ) -> usize {
        let Some(group) = luma
            .staged
            .get(first..)
            .and_then(<[Row]>::first_chunk::<GROUP_ROWS>)
        else {
            return 0;
        };
        let (mut x, mut held) = (0, None::<([u8; 8], Weights)>);
        while x + LANES <= width && x + REACH <= STAGE_STRIDE {
            if let Some(value) = flat.chunk_value(x / LANES) {
                let value = u8::try_from(value).unwrap_or(u8::MAX);
                for r in first..end {
                    let Some(target) = output
                        .get_mut((r - origin) * output_stride + x..)
                        .and_then(<[O]>::first_chunk_mut::<LANES>)
                    else {
                        return x;
                    };
                    O::store32(t, u8x32::splat(t, value), target);
                }
                x += LANES;
                continue;
            }
            let cells = match layout {
                LumaSubclassLayout::Uniform => &[0; 8],
                LumaSubclassLayout::Cells { values, cols } => match values
                    .get((first / 4) * cols + x / 4..)
                    .and_then(<[u8]>::first_chunk::<8>)
                {
                    Some(cells) => cells,
                    None => break,
                },
            };
            let (_, weights) = match &mut held {
                Some(held) if held.0 == *cells => held,
                slot if *cells == [cells[0]; 8] => {
                    let Some(class) = luma.classes.get(usize::from(cells[0])) else {
                        break;
                    };
                    slot.insert((*cells, uniform_weights(t, class)))
                }
                slot => slot.insert((*cells, mixed_weights(t, &luma.tables, cells))),
            };
            for r in first..end {
                let Some(rows) = group.get(r - first..).and_then(<[Row]>::first_chunk::<9>) else {
                    return x;
                };
                let Some(target) = output
                    .get_mut((r - origin) * output_stride + x..)
                    .and_then(<[O]>::first_chunk_mut::<LANES>)
                else {
                    return x;
                };
                let bytes: u8x32<Avx2> = filter_row(t, rows, x, weights).simd_into(t);
                O::store32(t, bytes, target);
            }
            x += LANES;
        }
        x
    }
}
