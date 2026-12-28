// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Basic/PAETH intra prediction primitive.

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m256i, __m512i, _mm256_castsi256_si128, _mm256_cvtepu8_epi16, _mm256_extracti128_si256,
    _mm256_set1_epi16, _mm512_abs_epi16, _mm512_add_epi16, _mm512_broadcast_i64x4,
    _mm512_castsi256_si512, _mm512_castsi512_si256, _mm512_cmple_epi16_mask, _mm512_cvtepi16_epi8,
    _mm512_cvtepu8_epi16, _mm512_extracti64x4_epi64, _mm512_inserti64x4,
    _mm512_mask_cmple_epi16_mask, _mm512_mask_mov_epi16, _mm512_set1_epi16, _mm512_sub_epi16,
};
use fearless_simd::{Bytes as _, Select as _, Simd, SimdBase, i16x16};
use splot_core::simd::SimdBackend;

use crate::intra_dc_math::{
    IntraLaneSample, validate_intra_edge_samples, validate_output_shape, validate_sample_type,
};
use crate::{BitDepth, IntraRectBlockSize, ReconSample, Result};

/// Caller-provided prepared edge samples for AV2 §7.13.2.2 basic prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraPaethEdges<'a, T: ReconSample> {
    left: &'a [T],
    above: &'a [T],
    top_left: T,
}

impl<'a, T: ReconSample> IntraPaethEdges<'a, T> {
    crate::pub_getters! {
        "Creates a prepared PAETH edge set."
        const fn new(left: &'a [T], above: &'a [T], top_left: T) -> Self => Self { left, above, top_left };
        "Returns prepared left edge samples."
        const fn left_samples(self) -> &'a [T] => self.left;
        "Returns prepared above edge samples."
        const fn above_samples(self) -> &'a [T] => self.above;
    }
}

#[inline]
pub(crate) fn paeth_kernel(backend: SimdBackend, size: IntraRectBlockSize) -> SimdBackend {
    if size.width() > 16 || (size.width() == 16 && size.height() > 4) {
        backend
    } else {
        backend.without_avx512()
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn byte_paeth_wide(size: IntraRectBlockSize) -> bool {
    size.width() != 32 || size.height() != 4
}

#[inline]
fn run_paeth<O: IntraLaneSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    left: &[O],
    above: &[O],
    top_left: u16,
    output: &mut [O],
    stride_samples: usize,
) {
    let backend = paeth_kernel(backend, size);
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4() {
        if byte_paeth_wide(size)
            && let (Some(v), Some(left), Some(above), Some(out)) = (
                backend.avx512_token(),
                O::u8_slice(left),
                O::u8_slice(above),
                O::u8_slice_mut(output),
            )
        {
            use fearless_simd::u8x64;
            let edges = (&left[..size.height()], above, top_left);
            return v.vectorize(
                #[inline(always)]
                || match size.width() {
                    16 => byte_rows::<_, u8x64<_>, 16, 4>(v, edges, out, stride_samples),
                    32 => byte_rows::<_, u8x64<_>, 32, 2>(v, edges, out, stride_samples),
                    _ => byte_rows::<_, u8x64<_>, 64, 1>(v, edges, out, stride_samples),
                },
            );
        }
        return O::run_paeth_v4(v4, size, (left, above, top_left), output, stride_samples);
    }
    splot_core::with_simd!(backend, simd => {
        paeth_rows(simd, size, left, above, top_left, output, stride_samples);
    });
}

/// Writes rectangular AV2 §7.13.2.2 basic/PAETH prediction into caller storage using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_paeth_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraPaethEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    macro_rules! dispatch {
        ($slice:ident, $slice_mut:ident, $tl:expr) => {
            if let (Some(left), Some(above), Some(output)) = (
                T::$slice(edges.left),
                T::$slice(edges.above),
                T::$slice_mut(&mut *output),
            ) {
                run_paeth(backend, size, left, above, $tl, output, stride_samples);
                return Ok(());
            }
        };
    }
    validate_sample_type::<T>(bit_depth)?;
    validate_intra_edge_samples(backend, edges.left, size.height(), bit_depth)?;
    validate_intra_edge_samples(backend, edges.above, size.width(), bit_depth)?;
    let corner = core::slice::from_ref(&edges.top_left);
    validate_intra_edge_samples(backend, corner, 1, bit_depth)?;
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "PAETH intra prediction output buffer length",
    )?;
    let tl = edges.top_left.to_u16();
    dispatch!(u16_slice, u16_slice_mut, tl);
    dispatch!(u8_slice, u8_slice_mut, tl);
    Err(crate::error::bad_depth::<T>(bit_depth))
}

#[inline(always)]
fn paeth_rows<S: Simd, O: IntraLaneSample>(
    simd: S,
    size: IntraRectBlockSize,
    left: &[O],
    above: &[O],
    top_left: u16,
    output: &mut [O],
    stride_samples: usize,
) {
    let (width, height) = (size.width(), size.height());
    if width >= 16
        && let (Some(left), Some(above), Some(output)) = (
            O::u8_slice(left),
            O::u8_slice(above),
            O::u8_slice_mut(output),
        )
    {
        use fearless_simd::{u8x32, u8x64};
        let edges = (&left[..height], above, top_left);
        return match width {
            16 => byte_rows::<_, u8x32<_>, 16, 2>(simd, edges, output, stride_samples),
            32 => byte_rows::<_, u8x32<_>, 32, 1>(simd, edges, output, stride_samples),
            _ => byte_rows::<_, u8x64<_>, 64, 1>(simd, edges, output, stride_samples),
        };
    }
    let top_left = i16x16::splat(simd, top_left as i16);
    let left = &left[..height];
    let edges = (left, above, top_left);
    match width {
        4 => narrow::<S, O, 4, 4>(simd, edges, output, stride_samples),
        8 => narrow::<S, O, 8, 2>(simd, edges, output, stride_samples),
        16 => broad::<S, O, 1>(simd, edges, output, stride_samples),
        32 => broad::<S, O, 2>(simd, edges, output, stride_samples),
        _ => broad::<S, O, 4>(simd, edges, output, stride_samples),
    }
}

#[inline(always)]
fn byte_rows<
    S: Simd,
    V: fearless_simd::SimdInt<S, Element = u8>,
    const W: usize,
    const R: usize,
>(
    simd: S,
    (left, above, corner): (&[u8], &[u8], u16),
    output: &mut [u8],
    stride: usize,
) {
    const { assert!(V::LEN == W * R && R <= 4) }
    let tl = V::splat(simd, corner as u8);
    let rows = [above.as_chunks::<W>().0[0]; R];
    let top = V::from_slice(simd, rows.as_flattened());
    let d_left = top.saturating_sub(tl) | tl.saturating_sub(top);
    let above_low = top.simd_lt(tl);
    let predict = {
        #[inline(always)]
        |left: V| {
            let d_top = left.saturating_sub(tl) | tl.saturating_sub(left);
            let small = d_left.min(d_top);
            let large = d_left.max(d_top);
            let opposite = above_low ^ left.simd_lt(tl);
            let use_corner = small.saturating_add(small).simd_gt(large);
            let side = d_left.simd_le(d_top).select(left, top);
            (opposite & use_corner).select(tl, side)
        }
    };
    if R == 1 {
        for (r, &v) in left.iter().enumerate() {
            predict(V::splat(simd, v)).store_slice(&mut output[r * stride..][..W]);
        }
        return;
    }
    for (group, values) in left.as_chunks::<R>().0.iter().enumerate() {
        let edge = if V::LEN == 64 {
            let values = [*values; W];
            let lanes = [0u8, 1, 2, 3].map(|i| [i; W]);
            let mask = V::from_slice(simd, &lanes.as_flattened()[..V::LEN]);
            V::from_slice(simd, values.as_flattened()).swizzle_dyn(mask.to_bytes())
        } else {
            let rows = values.map(|v| [v; W]);
            V::from_slice(simd, rows.as_flattened())
        };
        let result = predict(edge);
        let mut tile = [[0u8; W]; R];
        result.store_slice(tile.as_flattened_mut());
        for (i, pixels) in tile.iter().enumerate() {
            output[(group * R + i) * stride..][..W].copy_from_slice(pixels); // splot-copy-ok: publish one strided PAETH row
        }
    }
}

#[inline(always)]
fn broad<S: Simd, O: IntraLaneSample, const N: usize>(
    simd: S,
    (left, above, top_left): (&[O], &[O], i16x16<S>),
    output: &mut [O],
    stride: usize,
) {
    let chunks = above.as_chunks::<16>().0;
    let tops: [i16x16<S>; N] = core::array::from_fn(|c| O::load16(simd, &chunks[c]).bitcast());
    for (row, &sample) in left.iter().enumerate() {
        let edge = i16x16::splat(simd, sample.to_u16() as i16);
        let row = &mut output[row * stride..][..N * 16];
        for (dst, &top) in row.as_chunks_mut::<16>().0.iter_mut().zip(&tops) {
            O::store16(simd, paeth_lanes(top, edge, top_left).bitcast(), dst);
        }
    }
}

#[inline(always)]
fn narrow<S: Simd, O: IntraLaneSample, const W: usize, const R: usize>(
    simd: S,
    (left, above, top_left): (&[O], &[O], i16x16<S>),
    output: &mut [O],
    stride: usize,
) {
    const { assert!(W * R == 16) }
    let mut tile = [O::default(); 16];
    tile.as_chunks_mut::<W>()
        .0
        .fill(above.as_chunks::<W>().0[0]);
    let above = O::load16(simd, &tile).bitcast();
    for (i, rows) in left.as_chunks::<R>().0.iter().enumerate() {
        let mut values = [O::default(); 16];
        values[..R].copy_from_slice(rows); // splot-copy-ok: narrow PAETH row group
        let edge = O::load16(simd, &values).bitcast::<i16x16<S>>();
        let pair = edge.zip_low(edge);
        let quads = pair.zip_low(pair);
        let left = if W == 8 { quads.zip_low(quads) } else { quads };
        let pixels = paeth_lanes(above, left, top_left).bitcast();
        O::store16(simd, pixels, &mut values);
        for (r, samples) in values.as_chunks::<W>().0.iter().enumerate() {
            let start = (i * R + r) * stride;
            output[start..start + W].copy_from_slice(samples); // splot-copy-ok: publish one PAETH row
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_step_v4(
    above: __m512i,
    p_left: __m512i,
    above_minus_2tl: __m512i,
    left: __m512i,
    p_top: __m512i,
    top_left: __m512i,
) -> __m512i {
    let p_top_left = _mm512_abs_epi16(_mm512_add_epi16(above_minus_2tl, left));
    let take_top = _mm512_cmple_epi16_mask(p_top, p_top_left);
    let top_or_tl = _mm512_mask_mov_epi16(top_left, take_top, above);
    let le_top = _mm512_cmple_epi16_mask(p_left, p_top);
    let take_left = _mm512_mask_cmple_epi16_mask(le_top, p_left, p_top_left);
    _mm512_mask_mov_epi16(top_or_tl, take_left, left)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_load16_u8(src: &[u8; 16]) -> __m256i {
    _mm256_cvtepu8_epi16(crate::avx512_v4::load_u8x16(src))
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_load32_u8(src: &[u8; 32]) -> __m512i {
    _mm512_cvtepu8_epi16(crate::avx512_v4::load_u8x32(src))
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_store32_u8(dst: &mut [u8; 32], val: __m512i) {
    crate::avx512_v4::store_u8x32(dst, _mm512_cvtepi16_epi8(val));
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_store16_pair_u8(output: &mut [u8], row0: usize, stride: usize, val: __m512i) {
    let packed = _mm512_cvtepi16_epi8(val);
    crate::avx512_v4::store_u8x16_at(output, row0, _mm256_castsi256_si128(packed));
    crate::avx512_v4::store_u8x16_at(output, row0 + stride, _mm256_extracti128_si256::<1>(packed));
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn paeth_store16_pair_u16(output: &mut [u16], row0: usize, stride: usize, val: __m512i) {
    crate::avx512_v4::store_u16x16_at(output, row0, _mm512_castsi512_si256(val));
    crate::avx512_v4::store_u16x16_at(output, row0 + stride, _mm512_extracti64x4_epi64::<1>(val));
}

#[cfg(target_arch = "x86_64")]
macro_rules! impl_paeth_v4 {
    ($fn_name:ident, $ty:ty, $load16:path, $load32:path, $store16_pair:path, $store32:path) => {
        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        pub(crate) fn $fn_name(
            size: IntraRectBlockSize,
            (left, above, top_left): (&[$ty], &[$ty], u16),
            output: &mut [$ty],
            stride_samples: usize,
        ) {
            let (width, height) = (size.width(), size.height());
            debug_assert!(matches!(width, 16 | 32 | 64));
            let tl = _mm512_set1_epi16(top_left as i16);
            if width == 16 {
                let Some(ab_chunk) = above.first_chunk::<16>() else {
                    return;
                };
                let above512 = _mm512_broadcast_i64x4($load16(ab_chunk));
                let p_left = _mm512_abs_epi16(_mm512_sub_epi16(above512, tl));
                let base = _mm512_sub_epi16(_mm512_sub_epi16(above512, tl), tl);
                for (pair, &[l0, l1]) in left
                    .get(..height)
                    .unwrap_or_default()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .enumerate()
                {
                    let left512 = _mm512_inserti64x4::<1>(
                        _mm512_castsi256_si512(_mm256_set1_epi16(l0 as i16)),
                        _mm256_set1_epi16(l1 as i16),
                    );
                    let p_top = _mm512_abs_epi16(_mm512_sub_epi16(left512, tl));
                    let val = paeth_step_v4(above512, p_left, base, left512, p_top, tl);
                    $store16_pair(output, 2 * pair * stride_samples, stride_samples, val);
                }
                return;
            }
            if width == 32 {
                let Some(ab_chunk) = above.first_chunk::<32>() else {
                    return;
                };
                let a0 = $load32(ab_chunk);
                let pl0 = _mm512_abs_epi16(_mm512_sub_epi16(a0, tl));
                let b0 = _mm512_sub_epi16(_mm512_sub_epi16(a0, tl), tl);
                for (row, &l) in left.iter().take(height).enumerate() {
                    let lv = _mm512_set1_epi16(l as i16);
                    let pt = _mm512_abs_epi16(_mm512_sub_epi16(lv, tl));
                    if let Some(dst) = output
                        .get_mut(row * stride_samples..)
                        .and_then(<[$ty]>::first_chunk_mut::<32>)
                    {
                        $store32(dst, paeth_step_v4(a0, pl0, b0, lv, pt, tl));
                    }
                }
                return;
            }
            let ab_chunks = above.as_chunks::<32>().0;
            if ab_chunks.len() < 2 {
                return;
            }
            let a0 = $load32(&ab_chunks[0]);
            let pl0 = _mm512_abs_epi16(_mm512_sub_epi16(a0, tl));
            let b0 = _mm512_sub_epi16(_mm512_sub_epi16(a0, tl), tl);
            let a1 = $load32(&ab_chunks[1]);
            let pl1 = _mm512_abs_epi16(_mm512_sub_epi16(a1, tl));
            let b1 = _mm512_sub_epi16(_mm512_sub_epi16(a1, tl), tl);
            for (row, &l) in left.iter().take(height).enumerate() {
                let lv = _mm512_set1_epi16(l as i16);
                let pt = _mm512_abs_epi16(_mm512_sub_epi16(lv, tl));
                if let Some(dst) = output
                    .get_mut(row * stride_samples..)
                    .and_then(<[$ty]>::first_chunk_mut::<64>)
                {
                    let chunks = dst.as_chunks_mut::<32>().0;
                    $store32(&mut chunks[0], paeth_step_v4(a0, pl0, b0, lv, pt, tl));
                    $store32(&mut chunks[1], paeth_step_v4(a1, pl1, b1, lv, pt, tl));
                }
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
impl_paeth_v4!(
    paeth_rows_v4_u8,
    u8,
    paeth_load16_u8,
    paeth_load32_u8,
    paeth_store16_pair_u8,
    paeth_store32_u8
);

#[cfg(target_arch = "x86_64")]
impl_paeth_v4!(
    paeth_rows_v4_u16,
    u16,
    crate::avx512_v4::load_u16x16,
    crate::avx512_v4::load_u16x32,
    paeth_store16_pair_u16,
    crate::avx512_v4::store_u16x32
);

#[inline(always)]
fn paeth_lanes<S: Simd>(above: i16x16<S>, left: i16x16<S>, top_left: i16x16<S>) -> i16x16<S> {
    let p_left = (above - top_left).abs();
    let p_top = (left - top_left).abs();
    let p_top_left = (above + left - top_left - top_left).abs();
    let take_left = p_left.simd_le(p_top) & p_left.simd_le(p_top_left);
    let take_top = p_top.simd_le(p_top_left);
    take_left.select(left, take_top.select(above, top_left))
}

#[cfg(test)]
#[cfg(target_arch = "x86_64")]
#[path = "intra_basic_wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    use BitDepth::{Eight as B8, Ten as B10};

    pub(super) fn predict_paeth_sample<T: ReconSample>(lt: T, ab: T, tl: T) -> T {
        let [lv, av, tlv] = [lt, ab, tl].map(|sv| i32::from(sv.to_u16()));
        let base = av + lv - tlv;
        let (pl, pt, ptl) = (base.abs_diff(lv), base.abs_diff(av), base.abs_diff(tlv));
        if pl <= pt && pl <= ptl {
            lt
        } else if pt <= ptl {
            ab
        } else {
            tl
        }
    }

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    fn run<T: ReconSample + Eq + core::fmt::Debug>(
        bd: BitDepth,
        sz: IntraRectBlockSize,
        (lt, ab, tl): (&[T], &[T], T),
        out: &mut [T],
        st: usize,
    ) -> Result<()> {
        use splot_core::simd::{SimdPolicy, resolve_backend};

        let edges = IntraPaethEdges::new(lt, ab, tl);
        let initial = out.to_vec(); // splot-copy-ok: keep original PAETH output and padding for each policy
        let host = crate::test_backend();
        let result = predict_intra_paeth_rect_into_with(host, bd, sz, edges, out, st);
        for policy in [SimdPolicy::Sse2, SimdPolicy::Avx512] {
            let Ok(be) = resolve_backend(policy) else {
                continue;
            };
            let mut other = initial.clone(); // splot-copy-ok: isolate each PAETH backend
            let check = predict_intra_paeth_rect_into_with(be, bd, sz, edges, &mut other, st);
            assert_eq!(result, check);
            assert_eq!(&*out, other.as_slice());
        }
        result
    }

    #[test]
    fn paeth_candidates_validation_and_lanes_match_oracle() {
        for (lt, ab, tl, exp) in [
            ([30u8; 8], [12u8; 4], 10u8, 30u8),
            ([12; 8], [30; 4], 10, 30),
            ([0; 8], [20; 4], 10, 10),
        ] {
            let mut out = [99u8; 48];
            run(B8, rs(2, 3), (&lt, &ab, tl), &mut out, 6).unwrap();
            assert!(
                out.chunks_exact(6)
                    .all(|r| r == [exp, exp, exp, exp, 99, 99])
            );
        }
        assert_eq!(
            (
                predict_paeth_sample(10u8, 25, 20),
                predict_paeth_sample(25u8, 10, 20)
            ),
            (10, 10)
        );
        let (mut o8, mut o16) = ([0u8; 32], [7u16; 32]);
        assert!(run(B8, rs(2, 3), (&[1; 4], &[1; 4], 1), &mut o8, 4).is_err());
        assert!(run(B8, rs(2, 3), (&[1; 8], &[1; 8], 1), &mut o8, 4).is_err());
        assert!(
            run(B8, rs(2, 3), (&[1; 8], &[1, 2, 256, 4], 1), &mut o16, 4).is_err()
                && o16 == [7; 32]
        );
        assert!(run(B8, rs(2, 3), (&[1; 8], &[1; 4], 256), &mut o16, 4).is_err());
        assert!(matches!(
            run(B10, rs(2, 3), (&[1u8; 8], &[1; 4], 1), &mut o8, 4),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
        assert!(matches!(
            run(B8, rs(2, 3), (&[1; 8], &[1; 4], 1), &mut o8[..31], 3),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            run(B8, rs(2, 3), (&[1; 8], &[1; 4], 1), &mut o8[..31], 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            run(B8, rs(2, 3), (&[1u8; 8], &[1; 4], 1), &mut [], usize::MAX),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
        let mut state = 0x2545_f491_4f6c_dd1du64;
        for bd in [B8, B10] {
            let max = bd.max_sample();
            for (lw, lh) in (2..=6).flat_map(|w| (2..=6).map(move |h| (w, h))) {
                let (sz, st) = (rs(lw, lh), (1usize << lw) + 3);
                for pat in 0..5u8 {
                    let mut mk = |len: usize, sh: usize| -> Vec<u16> {
                        (0..len)
                            .map(|i| match pat {
                                0 => 0,
                                1 => max,
                                2 => max * u16::from(!(i + sh).is_multiple_of(2)),
                                3 if bd == B8 => {
                                    [0, 10, 25, 30, 20, 128, 127, 255][(i + sh * 2 + 4) % 8]
                                }
                                _ => (crate::lcg_next(&mut state) % (u64::from(max) + 1)) as u16,
                            })
                            .collect()
                    };
                    let (lt, ab, tl) = (mk(sz.height(), 0), mk(sz.width(), 1), mk(1, 0)[0]);
                    let mut w16 = vec![7u16; st * sz.height()];
                    run(bd, sz, (&lt, &ab, tl), &mut w16, st).unwrap();
                    assert!(w16.iter().enumerate().all(|(idx, &got)| {
                        let (row, col) = (idx / st, idx % st);
                        got == if col < sz.width() {
                            predict_paeth_sample(lt[row], ab[col], tl)
                        } else {
                            7
                        }
                    }));
                    if bd == B8 {
                        let nar = |vs: &[u16]| vs.iter().map(|&sv| sv as u8).collect::<Vec<_>>();
                        let (l8, a8, mut out8) = (nar(&lt), nar(&ab), vec![7u8; w16.len()]);
                        run(bd, sz, (&l8, &a8, tl as u8), &mut out8, st).unwrap();
                        assert_eq!(out8, nar(&w16));
                    }
                }
            }
        }
    }
}
