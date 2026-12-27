// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::arch::x86_64::{
    _mm512_mulhrs_epi16, _mm512_unpackhi_epi16, _mm512_unpackhi_epi32, _mm512_unpackhi_epi64,
    _mm512_unpacklo_epi16, _mm512_unpacklo_epi32, _mm512_unpacklo_epi64,
};
use fearless_simd::{
    Avx512, Bytes as _, Simd as _, SimdBase as _, SimdCombine as _, SimdFrom as _, SimdSplit as _,
    i16x8, i16x32, kernel, u8x64, u16x16, u16x32, u64x8,
};

use super::{DeblockEdge, LINES, REACH, ROWS, chunk_reach, chunk_writes};

type Words = i16x32<Avx512>;

#[inline(always)]
fn decide(simd: Avx512, rows: &mut [Words; ROWS], edges: [DeblockEdge; 8], writes: usize) -> bool {
    let packed = u64x8::load_array(simd, edges.map(|e| e.0)).bitcast::<u8x64<_>>();
    let offset = u64::from_le_bytes([8; 8]);
    let halves = u64x8::load_array(simd, [0, offset, 0, offset, 0, offset, 0, offset])
        .bitcast::<u16x32<_>>();
    let pattern = {
        #[inline(always)]
        |lo, hi| (halves + u16::from_le_bytes([lo, hi])).bitcast::<u8x64<_>>()
    };
    let read = {
        #[inline(always)]
        |v, mask| {
            simd.swizzle_dyn_within_blocks_u8x64(v, mask)
                .bitcast::<Words>()
        }
    };
    let field = {
        #[inline(always)]
        |lo, hi| read(packed, pattern(lo, hi))
    };
    super::portable::filter_words(
        simd,
        rows,
        [
            field(0, 1),
            field(2, 3),
            field(4, 7),
            field(5, 7),
            field(6, 7),
        ],
        writes,
        #[inline(always)]
        |v| {
            let spread = {
                #[inline(always)]
                |off| read(v.bitcast(), pattern(off, off + 1))
            };
            (spread(0) + spread(6) + 1) >> 1
        },
        #[inline(always)]
        |values, indices| {
            let table = i16x8::load_array(simd, values);
            let table = table.combine(table);
            read(
                table.combine(table).bitcast(),
                (indices * 0x0202 + 0x0100).bitcast(),
            )
        },
        #[inline(always)]
        |a, b| multiply(simd, a, b),
    )
}

kernel!(
    #[inline(always)]
    fn multiply(simd: Avx512, a: Words, b: Words) -> Words {
        Words::simd_from(simd, _mm512_mulhrs_epi16(a.into(), b.into()))
    }
);

kernel!(
    #[inline]
    fn chunk<const READ: usize>(
        simd: Avx512,
        plane: &mut [u16],
        stride: usize,
        at: usize,
        edges: [DeblockEdge; 8],
        max: i16,
    ) {
        let origin = at - REACH * stride;
        let plane = &mut plane[origin..origin + (ROWS - 1) * stride + 32];
        let mut rows = [Words::splat(simd, 0); ROWS];
        for i in REACH - READ..REACH + READ {
            let start = i * stride;
            rows[i] = u16x32::from_slice(simd, &plane[start..start + 32]).bitcast();
        }
        let writes = chunk_writes(READ);
        if !decide(simd, &mut rows, edges, writes) {
            return;
        }
        for i in REACH - writes..REACH + writes {
            let start = i * stride;
            rows[i]
                .max(0)
                .min(max)
                .bitcast::<u16x32<_>>()
                .store_slice(&mut plane[start..start + 32]);
        }
    }
);

#[inline]
pub(super) fn horizontal(
    simd: Avx512,
    samples: &mut [u16],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    max: i16,
) {
    for (i, &e) in edges.as_chunks::<8>().0.iter().enumerate() {
        let at = first + i * 8 * LINES;
        match chunk_reach(&e) {
            0 => {}
            3 => chunk::<3>(simd, samples, stride, at, e, max),
            5 => chunk::<5>(simd, samples, stride, at, e, max),
            _ => chunk::<8>(simd, samples, stride, at, e, max),
        }
    }
}

kernel!(
    #[inline(always)]
    fn transpose(simd: Avx512, x: [Words; 8]) -> [Words; 8] {
        super::transpose_lanes(
            x,
            #[inline(always)]
            |a, b| {
                [
                    Words::simd_from(simd, _mm512_unpacklo_epi16(a.into(), b.into())),
                    Words::simd_from(simd, _mm512_unpackhi_epi16(a.into(), b.into())),
                ]
            },
            #[inline(always)]
            |a, b| {
                [
                    Words::simd_from(simd, _mm512_unpacklo_epi32(a.into(), b.into())),
                    Words::simd_from(simd, _mm512_unpackhi_epi32(a.into(), b.into())),
                ]
            },
            #[inline(always)]
            |a, b| {
                [
                    Words::simd_from(simd, _mm512_unpacklo_epi64(a.into(), b.into())),
                    Words::simd_from(simd, _mm512_unpackhi_epi64(a.into(), b.into())),
                ]
            },
        )
    }
);

kernel!(
    #[inline]
    fn vertical_chunk<const READ: usize>(
        simd: Avx512,
        plane: &mut [u16],
        stride: usize,
        at: usize,
        edges: [DeblockEdge; 8],
        max: i16,
    ) {
        if stride > usize::MAX / 64 {
            return;
        }
        let start = at - REACH;
        let plane = &mut plane[start..start + 31 * stride + ROWS];
        let mut rows = [Words::splat(simd, 0); ROWS];
        for i in 0..8 {
            let load = {
                #[inline(always)]
                |j: usize| {
                    let x = (i + j * 8) * stride;
                    u16x16::from_slice(simd, &plane[x..x + ROWS]).split()
                }
            };
            let (a, b) = load(0);
            let (c, d) = load(1);
            let (e, f) = load(2);
            let (g, h) = load(3);
            rows[i] = a.combine(c).combine(e.combine(g)).bitcast();
            rows[i + 8] = b.combine(d).combine(f.combine(h)).bitcast();
        }
        for r in rows.as_chunks_mut::<8>().0 {
            *r = transpose(simd, *r);
        }
        let writes = chunk_writes(READ);
        if !decide(simd, &mut rows, edges, writes) {
            return;
        }
        for v in &mut rows[REACH - writes..REACH + writes] {
            *v = (*v).min(max).max(0);
        }
        for r in rows.as_chunks_mut::<8>().0 {
            *r = transpose(simd, *r);
        }
        for i in 0..8 {
            let split = {
                #[inline(always)]
                |v: Words| {
                    let (lo, hi) = v.bitcast::<u16x32<_>>().split();
                    let (a, b) = lo.split();
                    let (c, d) = hi.split();
                    [a, b, c, d]
                }
            };
            let a = split(rows[i]);
            let b = split(rows[i + 8]);
            for j in 0..4 {
                let x = (i + j * 8) * stride;
                a[j].combine(b[j]).store_slice(&mut plane[x..x + ROWS]);
            }
        }
    }
);

#[inline]
pub(super) fn vertical(
    simd: Avx512,
    plane: &mut [u16],
    stride: usize,
    first: usize,
    (edges, n, step): (&[DeblockEdge], usize, usize),
    max: i16,
) -> usize {
    let end = n / 8 * 8;
    for i in (0..end).step_by(8) {
        let at = first + i * LINES * stride;
        let e = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |j| edges[(i + j) * step],
        );
        match chunk_reach(&e) {
            0 => {}
            3 => vertical_chunk::<3>(simd, plane, stride, at, e, max),
            5 => vertical_chunk::<5>(simd, plane, stride, at, e, max),
            _ => vertical_chunk::<8>(simd, plane, stride, at, e, max),
        }
    }
    end
}
