// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 TIP hole-filling kernel (pure L1 ZMM, zero multiplies).

use crate::KernelSelection;

/// Grid dimension of one 16x16 TIP unit with a 1-cell border on every side.
#[cfg(any(target_arch = "x86_64", test))]
const TIP_GRID: usize = 18;

/// Runs § 7.10.3 TIP hole filling on `planes` using a single ZMM per row when
/// `x86-64-v4` is selected; returns `false` otherwise.
#[inline]
pub fn fill_tip_holes_v4(
    kernels: KernelSelection,
    planes: &mut [[i32; 324]; 3],
    rows: usize,
    cols: usize,
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && rows > 0
        && rows <= 16
        && cols > 0
        && cols <= 16
    {
        crate::avx512_v4::tip_fill_holes(v4, planes, rows, cols);
        return true;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, planes, rows, cols);
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_packed_row(planes: &[[i32; 324]; 3], at: usize) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let zero = _mm512_setzero_si512();
    let v = match planes[0].get(at..).and_then(<[i32]>::first_chunk::<16>) {
        Some(c) => crate::avx512_v4::load_i32x16(c),
        None => zero,
    };
    let r = match planes[1].get(at..).and_then(<[i32]>::first_chunk::<16>) {
        Some(c) => crate::avx512_v4::load_i32x16(c),
        None => zero,
    };
    let c = match planes[2].get(at..).and_then(<[i32]>::first_chunk::<16>) {
        Some(c) => crate::avx512_v4::load_i32x16(c),
        None => zero,
    };
    let c_masked = _mm512_and_si512(c, _mm512_set1_epi32(0xfff));
    _mm512_or_si512(
        _mm512_or_si512(_mm512_slli_epi32::<20>(r), _mm512_slli_epi32::<8>(c_masked)),
        v,
    )
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_packed_row(planes: &mut [[i32; 324]; 3], at: usize, packed: core::arch::x86_64::__m512i) {
    use core::arch::x86_64::*;
    let v = _mm512_and_si512(packed, _mm512_set1_epi32(1));
    let r = _mm512_srai_epi32::<20>(packed);
    let c = _mm512_srai_epi32::<20>(_mm512_slli_epi32::<12>(packed));
    if let Some(dst) = planes[0]
        .get_mut(at..)
        .and_then(<[i32]>::first_chunk_mut::<16>)
    {
        crate::avx512_v4::store_i32x16(dst, v);
    }
    if let Some(dst) = planes[1]
        .get_mut(at..)
        .and_then(<[i32]>::first_chunk_mut::<16>)
    {
        crate::avx512_v4::store_i32x16(dst, r);
    }
    if let Some(dst) = planes[2]
        .get_mut(at..)
        .and_then(<[i32]>::first_chunk_mut::<16>)
    {
        crate::avx512_v4::store_i32x16(dst, c);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pick_nonzero(
    a: core::arch::x86_64::__m512i,
    b: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let nz = _mm512_test_epi32_mask(a, a);
    _mm512_mask_mov_epi32(b, nz, a)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn fill_tip_holes_v4_impl(planes: &mut [[i32; 324]; 3], rows: usize, cols: usize) {
    use core::arch::x86_64::*;
    let rows = rows.min(16);
    if rows == 0 {
        return;
    }
    let zero = _mm512_setzero_si512();
    let idx = const { [0i32, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15] };
    let lanes = crate::avx512_v4::load_i32x16(&idx);
    let inside = _mm512_cmplt_epi32_mask(lanes, _mm512_set1_epi32(cols as i32));
    let mut swept_above = zero;
    let mut held_above = zero;
    for row in 1..=rows {
        let at = row * TIP_GRID + 1;
        let own = pick_nonzero(load_packed_row(planes, at), swept_above);
        let mut swept = own;
        if (_mm512_cmpeq_epi32_mask(own, zero) & inside) != 0 {
            swept = pick_nonzero(swept, _mm512_alignr_epi32::<15>(swept, zero));
            swept = pick_nonzero(swept, _mm512_alignr_epi32::<14>(swept, zero));
            swept = pick_nonzero(swept, _mm512_alignr_epi32::<12>(swept, zero));
            swept = _mm512_maskz_mov_epi32(
                inside,
                pick_nonzero(swept, _mm512_alignr_epi32::<8>(swept, zero)),
            );
        }
        let held = pick_nonzero(swept, _mm512_alignr_epi32::<1>(zero, own));
        if row > 1 {
            store_packed_row(planes, at - TIP_GRID, pick_nonzero(held_above, swept));
        }
        swept_above = swept;
        held_above = held;
    }
    store_packed_row(planes, rows * TIP_GRID + 1, held_above);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_scalar(planes: &mut [[i32; 324]; 3], rows: usize, cols: usize) {
        for row in 1..=rows {
            for col in 1..=cols {
                let index = row * TIP_GRID + col;
                let source = [planes[0][index], planes[1][index], planes[2][index]];
                let mut fill = |dst: usize| {
                    if planes[0][dst] == 0 {
                        planes[0][dst] = source[0];
                        planes[1][dst] = source[1];
                        planes[2][dst] = source[2];
                    }
                };
                if row > 1 {
                    fill(index - TIP_GRID);
                }
                if col > 1 {
                    fill(index - 1);
                }
                if row < rows {
                    fill(index + TIP_GRID);
                }
                if col < cols {
                    fill(index + 1);
                }
            }
        }
    }

    #[test]
    fn tip_v4_matches_scalar_across_shapes_and_masks() {
        let Some(resolved) =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).ok()
        else {
            return;
        };
        let kernels = KernelSelection::of(resolved);
        #[cfg(target_arch = "x86_64")]
        if std::env::var_os("SPLOT_REQUIRE_AVX512").is_some() {
            assert!(
                kernels.avx512_v4().is_some(),
                "SPLOT_REQUIRE_AVX512 set without Avx512V4"
            );
        }
        let expect_v4 = kernels.has_avx512_v4();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for &(rows, cols) in &[(1, 1), (4, 8), (8, 12), (16, 16), (16, 7), (9, 15)] {
            for _ in 0..32 {
                let mut a = [[0i32; 324]; 3];
                for r in 1..=rows {
                    for c in 1..=cols {
                        if crate::lcg_next(&mut seed).is_multiple_of(4) {
                            let idx = r * TIP_GRID + c;
                            a[0][idx] = 1;
                            a[1][idx] = (crate::lcg_next(&mut seed) as i32 & 0xfff) - 2048;
                            a[2][idx] = (crate::lcg_next(&mut seed) as i32 & 0xfff) - 2048;
                        }
                    }
                }
                let mut b = a;
                fill_scalar(&mut a, rows, cols);
                let ran = fill_tip_holes_v4(kernels, &mut b, rows, cols);
                assert_eq!(ran, expect_v4, "dispatch mismatch at {rows}x{cols}");
                if ran {
                    assert_eq!(a, b, "mismatch at {rows}x{cols}");
                }
            }
        }
    }
}
