// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.13.3.19 8-bit warp of an interior 8x8 section in byte lanes.

use std::sync::LazyLock;

use super::{
    ProjectedCenter, WARP_FILTER_CENTER, WARP_FILTER_TAPS, WARPED_FILTERS, WARPEDDIFF_PREC_BITS,
    WarpPredictBlockParams, WarpShear, WarpTables, two_tap_phase,
};
use crate::PlaneSlice;
use crate::format::ReconSample;

fn build_rows(even_odd: bool) -> Box<[[u8; WARP_FILTER_TAPS]; 512]> {
    let mut table = Box::new([[0u8; WARP_FILTER_TAPS]; 512]);
    for (dst, src) in table.iter_mut().zip(&WARPED_FILTERS) {
        *dst = core::array::from_fn(|t| src[if even_odd { (t % 4) * 2 + t / 4 } else { t }] as u8);
    }
    table
}

pub(super) static EVEN_ODD: LazyLock<Box<[[u8; WARP_FILTER_TAPS]; 512]>> =
    LazyLock::new(|| build_rows(true));
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) static NATURAL: LazyLock<Box<[[u8; WARP_FILTER_TAPS]; 512]>> =
    LazyLock::new(|| build_rows(false));

const _: () = {
    const GROUPS: [[usize; 4]; 6] = [
        [0, 2, 8, 8],
        [4, 6, 8, 8],
        [1, 3, 8, 8],
        [5, 7, 8, 8],
        [0, 2, 4, 6],
        [1, 3, 5, 7],
    ];
    let mut row = 0;
    while row < WARPED_FILTERS.len() {
        let taps = &WARPED_FILTERS[row];
        let (mut sum, mut k, mut g) = (0i16, 0, 0);
        while k < WARP_FILTER_TAPS {
            (sum, k) = (sum + taps[k] as i16, k + 1);
        }
        assert!(sum == 128);
        while g < 6 {
            let (mut pos, mut neg, mut m) = (0i16, 0i16, 0);
            while m < 4 {
                let idx = GROUPS[g][m];
                if idx < 8 {
                    let t = taps[idx] as i16;
                    pos += if t > 0 { t } else { 0 };
                    neg += if t < 0 { t } else { 0 };
                }
                m += 1;
            }
            assert!(pos <= 128 && neg >= -128);
            g += 1;
        }
        row += 1;
    }
};

pub(crate) struct Window<'a> {
    pub(super) rows: &'a [u8],
    pub(super) column: usize,
    pub(super) stride: usize,
}

impl<'a> Window<'a> {
    fn new(reference: &PlaneSlice<'a, u8>, (first_col, first_row): (usize, usize)) -> Option<Self> {
        let (rows, stride) = reference.rows_from(first_row)?;
        (first_col + 14 * stride + 16 <= rows.len()).then_some(Self {
            rows,
            column: first_col,
            stride,
        })
    }

    fn resolve(
        reference: &PlaneSlice<'a, u8>,
        origin: Option<(usize, usize)>,
        projected: &ProjectedCenter,
        params: &WarpPredictBlockParams,
    ) -> Option<Self> {
        if let Some(origin) = origin {
            return Self::new(reference, origin);
        }
        let (col, row) = projected
            .x4_int
            .checked_sub(7)
            .zip(projected.y4_int.checked_sub(7))?;
        let (backing, stride, origin) =
            reference.direct_padded_border_window(col, row, 15, 15, 16, params.bounds())?;
        Some(Self {
            rows: backing.get(origin..)?,
            column: 0,
            stride,
        })
    }
}

pub(super) fn section<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    reference: &PlaneSlice<'_, T>,
    (params, shear): (&WarpPredictBlockParams, &WarpShear),
    projected: &ProjectedCenter,
    origin: Option<(usize, usize)>,
    (round1, tables): (u32, WarpTables<'_>),
) -> Option<[[i32; 8]; 8]> {
    let shear = [shear.alpha, shear.beta, shear.gamma, shear.delta];
    let phases = [projected.sx4, projected.sy4];
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4() {
        let reference = reference.as_u8()?;
        if let Some(window) = Window::resolve(reference, origin, projected, params) {
            return Some(crate::avx512_v4::warp_section_u8(
                v4, &window, shear, phases, round1,
            ));
        }
        return crate::avx512_v4::warp_clipped_u8(
            v4, reference, params, projected, shear, phases, round1,
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        let reference = reference.as_u8()?;
        let tbl = (tables.1, tables.2);
        if let Some(window) = Window::resolve(reference, origin, projected, params) {
            return Some(avx2::section_tables(t, &window, tbl, shear, phases, round1));
        }
        return avx2::clipped(t, reference, params, projected, shear, phases, round1);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        let reference = reference.as_u8()?;
        if let Some(window) = Window::resolve(reference, origin, projected, params) {
            return Some(neon::section_tables(
                t, backend, &window, tables, shear, phases, round1,
            ));
        }
        return neon::clipped(
            t, backend, reference, params, projected, shear, phases, round1,
        );
    }
    let _ = (
        backend, reference, shear, phases, origin, params, round1, tables,
    );
    None
}

#[inline]
pub(super) fn key(phase: i32) -> u32 {
    const BIAS: i32 =
        (1 << (WARPEDDIFF_PREC_BITS - 1)) + (WARP_FILTER_CENTER << WARPEDDIFF_PREC_BITS);
    (phase.wrapping_add(BIAS) as u32) << (23 - WARPEDDIFF_PREC_BITS)
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn tap(table: &[[u8; 8]; 512], key: u32) -> i64 {
    i64::from_le_bytes(table[(key >> 23) as usize])
}

pub(crate) struct RowProjection {
    first: [i64; 2],
    step: [i64; 2],
    sub: [u32; 2],
    bounds: [i64; 4],
    size: [i64; 2],
}

impl RowProjection {
    #[inline]
    fn new(reference: &PlaneSlice<'_, u8>, params: &WarpPredictBlockParams) -> Self {
        let sub = [
            u32::from(params.subsampling_x),
            u32::from(params.subsampling_y),
        ];
        let [w0, w1, w2, w3, w4, w5] = params.warp_params.map(i64::from);
        let src_x = i64::from(params.block_x + 4) << sub[0];
        let src_y = i64::from(params.block_y + 4) << sub[1];
        Self {
            first: [w2 * src_x + w3 * src_y + w0, w4 * src_x + w5 * src_y + w1],
            step: [w2 << (3 + sub[0]), w4 << (3 + sub[0])],
            sub,
            bounds: params.bounds().map(i64::from),
            size: [reference.width() as i64, reference.height() as i64],
        }
    }
    #[inline]
    pub(super) fn place_window<'a>(
        &self,
        reference: &PlaneSlice<'a, u8>,
        section: usize,
        two_tap: bool,
    ) -> Option<(Window<'a>, [i32; 2])> {
        let [first_x, first_y, last_x, last_y] = self.bounds;
        let [width, height] = self.size;
        let x4 = (self.first[0] + section as i64 * self.step[0]) >> self.sub[0];
        let y4 = (self.first[1] + section as i64 * self.step[1]) >> self.sub[1];
        let (col, row) = ((x4 >> 16) - 7, (y4 >> 16) - 7);
        let phases = [(x4 & 0xffff) as i32, (y4 & 0xffff) as i32];
        if two_tap && two_tap_phase(phases[0]).is_some() {
            return None;
        }
        if col >= first_x
            && col + 14 <= last_x
            && col + 15 < width
            && row >= first_y
            && row + 14 <= last_y
            && row + 14 < height
        {
            return Some((
                Window::new(reference, (col as usize, row as usize))?,
                phases,
            ));
        }
        let (backing, stride, origin) = reference.direct_padded_border_window(
            i32::try_from(col).ok()?,
            i32::try_from(row).ok()?,
            15,
            15,
            16,
            [first_x as i32, first_y as i32, last_x as i32, last_y as i32],
        )?;
        Some((
            Window {
                rows: backing.get(origin..)?,
                column: 0,
                stride,
            },
            phases,
        ))
    }
}

type Placed<'a> = (&'a RowProjection, [i32; 4], usize, usize);

#[inline]
#[cfg_attr(target_arch = "x86_64", target_feature(enable = "avx2"))]
#[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
fn sections(
    reference: &PlaneSlice<'_, u8>,
    (projection, shear, sections, stride): Placed<'_>,
    output: &mut [u8],
    mut section: impl FnMut(&Window<'_>, [i32; 2], &mut [u8]),
) -> u64 {
    let two_tap = shear[0] == 0 && shear[1] == 0;
    let mut written = 0;
    for index in 0..sections {
        let Some((window, phases)) = projection.place_window(reference, index, two_tap) else {
            continue;
        };
        let Some(target) = output.get_mut(8 * index..8 * index + 7 * stride + 8) else {
            continue;
        };
        section(&window, phases, target);
        written |= 1 << index;
    }
    written
}

pub(super) fn put_row<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    shear: &WarpShear,
    sections: usize,
    output: &mut [T],
    stride: usize,
) -> u64 {
    const LIMIT: i32 = 1 << 20;
    if sections > 64
        || !(0..LIMIT).contains(&params.block_x)
        || !(0..LIMIT).contains(&params.block_y)
    {
        return 0;
    }
    let (Some(reference), Some(output)) = (reference.as_u8(), T::u8_slice_mut(output)) else {
        return 0;
    };
    let projection = RowProjection::new(reference, params);
    let shear = [shear.alpha, shear.beta, shear.gamma, shear.delta];
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4() {
        return crate::avx512_v4::warp_put_row_u8(
            v4,
            reference,
            &projection,
            shear,
            sections,
            stride,
            output,
        );
    }
    let placed = (&projection, shear, sections, stride);
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token() {
        return avx2::put_row(token, reference, placed, output);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(token) = backend.neon_token() {
        return neon::put_row(token, backend, reference, placed, output);
    }
    let _ = (backend, placed, output);
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) mod avx2 {
    use super::{EVEN_ODD, NATURAL, Placed, WARPEDDIFF_PREC_BITS, Window, key, sections};
    use crate::PlaneSlice;
    use crate::gather::rows_u64;
    use crate::warp_prediction::INTER_ROUND1_NON_COMPOUND;
    use core::arch::x86_64::*;
    use fearless_simd::{Avx2, SimdBase, SimdFrom, i32x8, u8x16, u8x32};

    pub(in crate::warp_prediction) const fn shuffle(first: usize) -> [u8; 32] {
        let mut out = [0; 32];
        let mut lane = 0;
        while lane < 32 {
            let column = first + (lane / 16) * 4 + (lane % 16) / 8;
            let tap = lane % 8;
            out[lane] = (column + (tap % 4) * 2 + tap / 4) as u8;
            lane += 1;
        }
        out
    }

    const SHUFFLE_A: [u8; 32] = shuffle(0);
    const SHUFFLE_B: [u8; 32] = shuffle(2);

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn section(t: Avx2, w: &Window<'_>, s: [i32; 4], p: [i32; 2], r: u32) -> [[i32; 8]; 8] {
            section_tables(t, w, (&EVEN_ODD, &NATURAL), s, p, r)
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn section_tables(t: Avx2, window: &Window<'_>, tables: (&[[u8; 8]; 512], &[[u8; 8]; 512]), shear: [i32; 4], phases: [i32; 2], round1: u32) -> [[i32; 8]; 8] {
            let shift = _mm_cvtsi32_si128(round1 as i32 + 8);
            warp_sums(t, window, tables, shear, phases, round1)
                .map(|sum| i32x8::<Avx2>::simd_from(t, _mm256_sra_epi32(sum, shift)).to_array())
        }
    }

    fearless_simd::kernel! {
        pub(super) fn clipped(t: Avx2, reference: &PlaneSlice<'_, u8>, params: &super::WarpPredictBlockParams, projected: &super::ProjectedCenter, shear: [i32; 4], phases: [i32; 2], round1: u32) -> Option<[[i32; 8]; 8]> {
            let width = reference.width();
            if width < 16 { return None; }
            let limit = (width - 1).min(i32::MAX as usize) as i64;
            let (lo, hi, col) = (i64::from(params.first_x).min(limit), i64::from(params.last_x).min(limit), i64::from(projected.x4_int) - 7);
            let start = (col.clamp(lo, hi) as usize).min(width - 16);
            let indices: __m128i = u8x16::load_array(t, core::array::from_fn(|i| ((col + i as i64).clamp(lo, hi) - start as i64) as u8)).into();
            let mut samples = [[0u8; 16]; 15];
            for (i, out) in samples.iter_mut().enumerate() {
                let y = (i64::from(projected.y4_int) + i as i64 - 7).clamp(i64::from(params.first_y), i64::from(params.last_y));
                u8x16::<Avx2>::simd_from(t, _mm_shuffle_epi8(u8x16::load_array_ref(t, reference.row(y as usize).get(start..)?.first_chunk::<16>()?).into(), indices)).store_array(out);
            }
            Some(section(t, &Window { rows: samples.as_flattened(), column: 0, stride: 16 }, shear, phases, round1))
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn put_row(t: Avx2, reference: &PlaneSlice<'_, u8>, placed: Placed<'_>, output: &mut [u8]) -> u64 {
            const ROUND1: i32 = INTER_ROUND1_NON_COMPOUND as i32;
            let (_, shear, _, stride) = placed;
            let tables = (&**EVEN_ODD, &**NATURAL);
            sections(reference, placed, output, |window, phases, target| {
                let rows = warp_sums(t, window, tables, shear, phases, INTER_ROUND1_NON_COMPOUND);
                for (pair, rows) in rows.chunks_exact(2).enumerate() {
                    let words = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(
                        _mm256_srai_epi32::<{ ROUND1 + 8 }>(rows[0]),
                        _mm256_srai_epi32::<{ ROUND1 + 8 }>(rows[1]),
                    ));
                    let bytes = _mm256_packus_epi16(words, words);
                    let lines = [_mm_cvtsi128_si64(_mm256_castsi256_si128(bytes)), _mm_cvtsi128_si64(_mm256_extracti128_si256::<1>(bytes))];
                    for (row, line) in (2 * pair..).zip(lines) {
                        if let Some(slot) = target.get_mut(row * stride..).and_then(<[u8]>::first_chunk_mut::<8>) {
                            *slot = line.to_le_bytes();
                        }
                    }
                }
            })
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn column_keys(first: u32, step: i32) -> __m256i {
        let columns = _mm256_mullo_epi32(
            _mm256_set1_epi32(step),
            _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7),
        );
        _mm256_add_epi32(_mm256_set1_epi32(first as i32), columns)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn filters<const SHARED: bool>(table: &[[u8; 8]; 512], keys: __m256i) -> (__m256i, __m256i) {
        let rows = _mm256_srli_epi32::<23>(keys);
        if SHARED {
            let first = _mm256_extract_epi32::<0>(rows);
            if first == _mm256_extract_epi32::<7>(rows) {
                let weights = _mm256_set1_epi64x(i64::from_le_bytes(table[first as usize & 511]));
                return (weights, weights);
            }
        }
        (
            rows_u64(table, _mm256_castsi256_si128(rows)),
            rows_u64(table, _mm256_extracti128_si256::<1>(rows)),
        )
    }

    #[inline]
    pub(in crate::warp_prediction) const fn shared_shear(shear: i32) -> bool {
        7 * shear.unsigned_abs() < 1 << WARPEDDIFF_PREC_BITS
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn warp_sums(
        t: Avx2,
        window: &Window<'_>,
        (even_odd, natural): (&[[u8; 8]; 512], &[[u8; 8]; 512]),
        [alpha, beta, gamma, delta]: [i32; 4],
        [sx4, sy4]: [i32; 2],
        round1: u32,
    ) -> [__m256i; 8] {
        let pairs = if shared_shear(alpha) {
            horizontal::<true>(t, window, even_odd, alpha, beta, sx4)
        } else {
            horizontal::<false>(t, window, even_odd, alpha, beta, sx4)
        };
        if shared_shear(gamma) {
            vertical::<true>(&pairs, natural, gamma, delta, sy4, round1)
        } else {
            vertical::<false>(&pairs, natural, gamma, delta, sy4, round1)
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn horizontal<const SHARED: bool>(
        t: Avx2,
        window: &Window<'_>,
        even_odd: &[[u8; 8]; 512],
        alpha: i32,
        beta: i32,
        sx4: i32,
    ) -> [__m256i; 14] {
        let shuffle_a: __m256i = u8x32::load_array(t, SHUFFLE_A).into();
        let shuffle_b: __m256i = u8x32::load_array(t, SHUFFLE_B).into();
        let (scale, bias) = (_mm256_set1_epi16(1 << 13), _mm256_set1_epi32(1 << 15));
        let step = |shear: i32| shear << (23 - WARPEDDIFF_PREC_BITS);
        let first = key(sx4.wrapping_sub(7 * beta).wrapping_sub(4 * alpha));
        let mut keys = column_keys(first, step(alpha));
        let row_step = _mm256_set1_epi32(step(beta));
        let mut source_at = window.column;
        let mut next_row = || {
            let (taps_a, taps_b) = filters::<SHARED>(even_odd, keys);
            keys = _mm256_add_epi32(keys, row_step);
            let source = window
                .rows
                .get(source_at..)
                .and_then(<[u8]>::first_chunk::<16>)
                .map_or(_mm_setzero_si128(), |bytes| {
                    u8x16::load_array_ref(t, bytes).into()
                });
            source_at += window.stride;
            let source = _mm256_broadcastsi128_si256(source);
            let a = _mm256_maddubs_epi16(_mm256_shuffle_epi8(source, shuffle_a), taps_a);
            let b = _mm256_maddubs_epi16(_mm256_shuffle_epi8(source, shuffle_b), taps_b);
            _mm256_add_epi32(_mm256_madd_epi16(_mm256_hadd_epi16(a, b), scale), bias)
        };
        let mut previous = next_row();
        core::array::from_fn(|_| {
            let next = next_row();
            let pair = _mm256_blend_epi16::<0xaa>(_mm256_srli_epi32::<16>(previous), next);
            previous = next;
            pair
        })
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn vertical<const SHARED: bool>(
        pairs: &[__m256i; 14],
        natural: &[[u8; 8]; 512],
        gamma: i32,
        delta: i32,
        sy4: i32,
        round1: u32,
    ) -> [__m256i; 8] {
        let step = |shear: i32| shear << (23 - WARPEDDIFF_PREC_BITS);
        let round = _mm256_set1_epi32(1 << (round1 + 7));
        let zero = _mm256_setzero_si256();
        let first = key(sy4.wrapping_sub(4 * delta).wrapping_sub(4 * gamma));
        let mut keys = column_keys(first, step(gamma));
        let row_step = _mm256_set1_epi32(step(delta));
        core::array::from_fn(|row| {
            let (near, far) = filters::<SHARED>(natural, keys);
            keys = _mm256_add_epi32(keys, row_step);
            let low = _mm256_unpacklo_epi16(near, far);
            let high = _mm256_unpackhi_epi16(near, far);
            let near = _mm256_unpacklo_epi16(low, high);
            let far = _mm256_unpackhi_epi16(low, high);
            let weights = [
                _mm256_unpacklo_epi8(zero, near),
                _mm256_unpackhi_epi8(zero, near),
                _mm256_unpacklo_epi8(zero, far),
                _mm256_unpackhi_epi8(zero, far),
            ];
            let mut sum = round;
            for (pair, &weights) in weights.iter().enumerate() {
                sum = _mm256_add_epi32(sum, _mm256_madd_epi16(pairs[row + 2 * pair], weights));
            }
            sum
        })
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::{Placed, WARPEDDIFF_PREC_BITS, WarpTables, Window, key, sections, tap};
    use crate::PlaneSlice;
    use crate::subpel_mc::dot;
    use crate::warp_prediction::{INTER_ROUND0, INTER_ROUND1_NON_COMPOUND, warp_tables};
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, SimdBase, SimdCombine, SimdFrom, SimdInto, i16x8, i32x4, u8x16};
    use splot_core::simd::SimdBackend;

    type Tbl = [[u8; 8]; 512];

    const fn column_pair(first: usize) -> [u8; 16] {
        let mut out = [0; 16];
        let mut lane = 0;
        while lane < 16 {
            let tap = lane % 8;
            out[lane] = (first + lane / 8 + (tap % 4) * 2 + tap / 4) as u8;
            lane += 1;
        }
        out
    }

    const COLUMN_PAIRS: [[u8; 16]; 4] = [
        column_pair(0),
        column_pair(2),
        column_pair(4),
        column_pair(6),
    ];

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn section(t: Neon, b: SimdBackend, w: &Window<'_>, s: [i32; 4], p: [i32; 2], r: u32) -> [[i32; 8]; 8] {
            section_tables(t, b, w, warp_tables(), s, p, r)
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn section_tables(t: Neon, backend: SimdBackend, window: &Window<'_>, tables: WarpTables<'_>, shear: [i32; 4], phases: [i32; 2], round1: u32) -> [[i32; 8]; 8] {
            let shift = vdupq_n_s32(-(round1 as i32));
            let mut out = [[0i32; 8]; 8];
            for (out, [low, high]) in out.iter_mut().zip(dot::run(backend, Sums(window, tables, shear, phases))) {
                let (lo, hi): (i32x4<Neon>, i32x4<Neon>) = (vrshlq_s32(low, shift).simd_into(t), vrshlq_s32(high, shift).simd_into(t));
                lo.combine(hi).store_array(out);
            }
            out
        }
    }

    fearless_simd::kernel! {
        pub(super) fn clipped(t: Neon, backend: SimdBackend, reference: &PlaneSlice<'_, u8>, params: &super::WarpPredictBlockParams, projected: &super::ProjectedCenter, shear: [i32; 4], phases: [i32; 2], round1: u32) -> Option<[[i32; 8]; 8]> {
            let width = reference.width();
            if width < 16 { return None; }
            let limit = (width - 1).min(i32::MAX as usize) as i64;
            let (lo, hi, col) = (i64::from(params.first_x).min(limit), i64::from(params.last_x).min(limit), i64::from(projected.x4_int) - 7);
            let start = (col.clamp(lo, hi) as usize).min(width - 16);
            let indices: uint8x16_t = u8x16::load_array(t, core::array::from_fn(|i| ((col + i as i64).clamp(lo, hi) - start as i64) as u8)).into();
            let mut samples = [[0u8; 16]; 15];
            for (i, out) in samples.iter_mut().enumerate() {
                let y = (i64::from(projected.y4_int) + i as i64 - 7).clamp(i64::from(params.first_y), i64::from(params.last_y));
                u8x16::<Neon>::simd_from(t, vqtbl1q_u8(u8x16::load_array_ref(t, reference.row(y as usize).get(start..)?.first_chunk::<16>()?).into(), indices)).store_array(out);
            }
            Some(section(t, backend, &Window { rows: samples.as_flattened(), column: 0, stride: 16 }, shear, phases, round1))
        }
    }

    fearless_simd::kernel! {
        #[inline]
        pub(super) fn put_row(_t: Neon, backend: SimdBackend, reference: &PlaneSlice<'_, u8>, placed: Placed<'_>, output: &mut [u8]) -> u64 {
            const ROUND1: i32 = INTER_ROUND1_NON_COMPOUND as i32;
            let (_, shear, _, stride) = placed;
            let tables = warp_tables();
            sections(reference, placed, output, |window, phases, target| {
                for (row, [low, high]) in dot::run(backend, Sums(window, tables, shear, phases)).into_iter().enumerate() {
                    let words = vcombine_u16(vqrshrun_n_s32::<ROUND1>(low), vqrshrun_n_s32::<ROUND1>(high));
                    let line = vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovn_u16(words)));
                    if let Some(slot) = target.get_mut(row * stride..).and_then(<[u8]>::first_chunk_mut::<8>) {
                        *slot = line.to_le_bytes();
                    }
                }
            })
        }
    }

    const fn window(first: usize) -> [u8; 16] {
        let mut out = [0; 16];
        let mut lane = 0;
        while lane < 16 {
            out[lane] = (first + lane / 4 + lane % 4) as u8;
            lane += 1;
        }
        out
    }

    const WINDOWS: [[u8; 16]; 3] = [window(0), window(4), window(8)];

    struct Sums<'a, 'w>(&'a Window<'w>, WarpTables<'a>, [i32; 4], [i32; 2]);

    impl Sums<'_, '_> {
        #[inline]
        #[target_feature(enable = "neon,dotprod")]
        fn dot(self, t: Neon) -> [[int32x4_t; 2]; 8] {
            let Self(window, tables, shear, phases) = self;
            let rows = sdot_rows(t, window, tables.2, [shear[0], shear[1]], phases[0]);
            vertical(t, rows, tables.0, shear, phases[1])
        }
    }

    #[allow(
        unsafe_code,
        reason = "the dot-product selection enters these methods on a CPU detected to have the feature"
    )]
    impl dot::Job for Sums<'_, '_> {
        type Output = [[int32x4_t; 2]; 8];

        #[cfg(test)]
        const CALLABLE: &'static str = "warp.byte.neon";

        #[inline]
        fn usdot_wins(&self) -> bool {
            false
        }

        #[cfg(test)]
        fn direct_rank(&self) -> u8 {
            1
        }

        #[inline]
        fn mla(self, t: Neon) -> Self::Output {
            let Self(window, tables, shear, phases) = self;
            mla_sums(t, window, tables, shear, phases)
        }

        /// Safety: caller verified dotprod.
        #[target_feature(enable = "neon,dotprod")]
        unsafe fn sdot(self, t: Neon) -> Self::Output {
            self.dot(t)
        }

        /// Safety: caller verified i8mm.
        #[target_feature(enable = "neon,dotprod,i8mm")]
        unsafe fn usdot(self, t: Neon) -> Self::Output {
            self.dot(t)
        }
    }

    fearless_simd::kernel! {
        #[inline]
        fn mla_sums(t: Neon, window: &Window<'_>, tables: WarpTables<'_>, shear: [i32; 4], phases: [i32; 2]) -> [[int32x4_t; 2]; 8] {
            let rows = mla_rows(t, window, tables.1, [shear[0], shear[1]], phases[0]);
            vertical(t, rows, tables.0, shear, phases[1])
        }
    }

    #[inline]
    fn step(shear: i32) -> u32 {
        (shear << (23 - WARPEDDIFF_PREC_BITS)) as u32
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn filter(table: &[[u8; 8]; 512], [first, column_step]: [u32; 2], column: u32) -> int8x8_t {
        vcreate_s8(tap(table, first.wrapping_add(column.wrapping_mul(column_step))) as u64)
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn horizontal(
        t: Neon,
        window: &Window<'_>,
        [alpha, beta]: [i32; 2],
        sx4: i32,
        row_sums: impl Fn(int8x16_t, [u32; 2]) -> [int32x4_t; 2],
    ) -> [int16x8_t; 15] {
        const ROUND0: i32 = INTER_ROUND0 as i32;
        let sign = vdupq_n_u8(0x80);
        let (column_step, row_step) = (step(alpha), step(beta));
        let mut row_key =
            core::hint::black_box(key(sx4.wrapping_sub(7 * beta).wrapping_sub(4 * alpha)));
        core::array::from_fn(|row| {
            let first = row_key;
            row_key = row_key.wrapping_add(row_step);
            let source: uint8x16_t = window
                .rows
                .get(window.column + row * window.stride..)
                .and_then(<[u8]>::first_chunk::<16>)
                .map_or(vdupq_n_u8(0), |bytes| {
                    u8x16::load_array_ref(t, bytes).into()
                });
            let source = vreinterpretq_s8_u8(veorq_u8(source, sign));
            let [low, high] = row_sums(source, [first, column_step]);
            vcombine_s16(vqrshrn_n_s32::<ROUND0>(low), vqrshrn_n_s32::<ROUND0>(high))
        })
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn mla_rows(t: Neon, w: &Window<'_>, tbl: &Tbl, sh: [i32; 2], sx4: i32) -> [int16x8_t; 15] {
        let columns: [uint8x16_t; 4] = COLUMN_PAIRS.map(|lanes| u8x16::load_array(t, lanes).into());
        let bias = vdupq_n_s32(128 * 128);
        horizontal(t, w, sh, sx4, |source, keys| {
            let filter = |column| filter(tbl, keys, column);
            let taps: [int8x16_t; 4] = if sh[0] == 0 {
                [vcombine_s8(filter(0), filter(0)); 4]
            } else {
                core::array::from_fn(|pair| {
                    let column = 2 * pair as u32;
                    vcombine_s8(filter(column), filter(column + 1))
                })
            };
            let pairs: [int16x8_t; 4] = core::array::from_fn(|pair| {
                let bytes = vqtbl1q_s8(source, columns[pair]);
                let low = vmull_s8(vget_low_s8(bytes), vget_low_s8(taps[pair]));
                vpaddq_s16(low, vmull_high_s8(bytes, taps[pair]))
            });
            [
                vpadalq_s16(bias, vpaddq_s16(pairs[0], pairs[1])),
                vpadalq_s16(bias, vpaddq_s16(pairs[2], pairs[3])),
            ]
        })
    }

    #[inline]
    #[target_feature(enable = "neon,dotprod")]
    fn sdot_rows(t: Neon, w: &Window<'_>, tbl: &Tbl, sh: [i32; 2], sx4: i32) -> [int16x8_t; 15] {
        let windows: [uint8x16_t; 3] = WINDOWS.map(|lanes| u8x16::load_array(t, lanes).into());
        let bias = vdupq_n_s32(128 * 128);
        horizontal(t, w, sh, sx4, |source, keys| {
            let filter = |column| filter(tbl, keys, column);
            let words = vreinterpretq_s32_s8;
            let taps: [[int8x16_t; 2]; 2] = if sh[0] == 0 {
                let taps = words(vcombine_s8(filter(0), filter(0)));
                [[vdupq_laneq_s32::<0>(taps), vdupq_laneq_s32::<1>(taps)]
                    .map(|taps| vreinterpretq_s8_s32(taps)); 2]
            } else {
                [0, 4].map(|first| {
                    let (near, far) = (
                        words(vcombine_s8(filter(first), filter(first + 1))),
                        words(vcombine_s8(filter(first + 2), filter(first + 3))),
                    );
                    [vuzp1q_s32(near, far), vuzp2q_s32(near, far)]
                        .map(|taps| vreinterpretq_s8_s32(taps))
                })
            };
            let bytes = windows.map(|lanes| vqtbl1q_s8(source, lanes));
            [0, 1].map(|half| {
                let sum = vdotq_s32(bias, bytes[half], taps[half][0]);
                vdotq_s32(sum, bytes[half + 1], taps[half][1])
            })
        })
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn vertical(
        t: Neon,
        horizontal: [int16x8_t; 15],
        warped_taps: &[[i16; 8]; 512],
        [_, _, gamma, delta]: [i32; 4],
        sy4: i32,
    ) -> [[int32x4_t; 2]; 8] {
        let rows: [[int16x8_t; 2]; 14] = core::array::from_fn(|row| {
            let (a, b) = (horizontal[row], horizontal[row + 1]);
            [vzip1q_s16(a, b), vzip2q_s16(a, b)]
        });
        let (column_step, row_step) = (step(gamma), step(delta));
        let mut row_key =
            core::hint::black_box(key(sy4.wrapping_sub(4 * delta).wrapping_sub(4 * gamma)));
        core::array::from_fn(|row| {
            let first = row_key;
            row_key = row_key.wrapping_add(row_step);
            let filter = |column: u32| -> int32x4_t {
                let key = first.wrapping_add(column.wrapping_mul(column_step));
                let taps: int16x8_t =
                    i16x8::load_array_ref(t, &warped_taps[(key >> 23) as usize]).into();
                vreinterpretq_s32_s16(taps)
            };
            let weights: [[int16x8_t; 2]; 4] = if gamma == 0 {
                let taps = filter(0);
                [
                    vdupq_laneq_s32::<0>(taps),
                    vdupq_laneq_s32::<1>(taps),
                    vdupq_laneq_s32::<2>(taps),
                    vdupq_laneq_s32::<3>(taps),
                ]
                .map(|pair| [vreinterpretq_s16_s32(pair); 2])
            } else {
                let half = |first: u32| {
                    let [c0, c1, c2, c3] = [0, 1, 2, 3].map(|column| filter(first + column));
                    let (low, high) = (vzip1q_s32(c0, c1), vzip2q_s32(c0, c1));
                    let (far_low, far_high) = (vzip1q_s32(c2, c3), vzip2q_s32(c2, c3));
                    let words = vreinterpretq_s64_s32;
                    [
                        vzip1q_s64(words(low), words(far_low)),
                        vzip2q_s64(words(low), words(far_low)),
                        vzip1q_s64(words(high), words(far_high)),
                        vzip2q_s64(words(high), words(far_high)),
                    ]
                };
                let (low, high) = (half(0), half(4));
                core::array::from_fn(|pair| {
                    [low[pair], high[pair]].map(|half| vreinterpretq_s16_s64(half))
                })
            };
            [0, 1].map(|half| {
                let (pair, weight) = (rows[row][half], weights[0][half]);
                let mut near = vmull_s16(vget_low_s16(pair), vget_low_s16(weight));
                let mut far = vmull_high_s16(pair, weight);
                for tap in 1..4 {
                    let (pair, weight) = (rows[row + 2 * tap][half], weights[tap][half]);
                    near = vmlal_s16(near, vget_low_s16(pair), vget_low_s16(weight));
                    far = vmlal_high_s16(far, pair, weight);
                }
                vpaddq_s32(near, far)
            })
        })
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
#[path = "eight_bit/registered.rs"]
mod registered;
