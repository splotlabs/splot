// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion search on 8-bit analysis planes and 8/10-bit closed-loop luma.
//! The maximum 8x8 SAD is 64 × 1023 = 65_472. Larger HME blocks sum in u32.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdInt as _, SimdIntWiden as _, SimdMask as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, u8x16, u8x32, u16x8, u16x16, u32x4, u32x8, u64x2, u64x4,
};

use splot_core::simd::SimdBackend;
use splot_recon::ReconSample;

use super::distortion::{
    byte_sad, bytes8x4, bytes16x2, group_sads, load8x2, pair_groups, sample_sad, window,
};
use super::{BlockDims, copy_short, lanes32};

/// The positions one SAD call scores, one sample apart horizontally.
pub(crate) const WAYS: usize = 4;

/// A block's best vector and its SAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Motion {
    /// SAD of the block at `mv`.
    pub(crate) sad: u32,
    /// Full-sample vector `[x, y]` at the plane's resolution.
    pub(crate) mv: [i16; 2],
}

impl Motion {
    /// No vector yet: every SAD beats it.
    pub(crate) const NONE: Self = Self {
        sad: u32::MAX,
        mv: [0, 0],
    };
}

/// Whether the 8x8 blocks of a `cols` x `rows` grid fit `src` and, with
/// [`WAYS`] - 1 more columns, `refs`.
fn grid_fits(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    cols: usize,
    rows: usize,
) -> bool {
    let width = cols * 8;
    let needed = |stride: usize, extra: usize| (rows * 8 - 1) * stride + width + extra;
    cols > 0
        && rows > 0
        && src_stride >= width
        && ref_stride >= width + WAYS - 1
        && src.len() >= needed(src_stride, 0)
        && refs.len() >= needed(ref_stride, WAYS - 1)
}

/// `out[b][lane]`: the SAD of 8x8 block `b` of a `cols`-wide grid of `src`
/// against `refs` moved right by `lane` samples. A grid that does not fit
/// its planes scores `u32::MAX` everywhere.
#[cfg(test)]
pub(super) fn sad8x8_x4_scalar(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    cols: usize,
    out: &mut [[u32; WAYS]],
) {
    let rows = out.len() / cols.max(1);
    if !grid_fits((src, src_stride), (refs, ref_stride), cols, rows) {
        out.fill([u32::MAX; WAYS]);
        return;
    }
    for (index, sads) in out.iter_mut().enumerate().take(cols * rows) {
        let (x, y) = (index % cols * 8, index / cols * 8);
        *sads = core::array::from_fn(|lane| {
            (0..64)
                .map(|i| {
                    let (dy, dx) = (y + i / 8, x + i % 8);
                    u32::from(src[dy * src_stride + dx].abs_diff(refs[dy * ref_stride + dx + lane]))
                })
                .sum()
        });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Grid<S: Simd> {
    pub(crate) simd: S,
    pub(crate) backend: Option<SimdBackend>,
}

impl<S: Simd> Grid<S> {
    /// [`sad8x8_x4_scalar`] with four blocks in each vector.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(crate) fn sad8x8_x4(
        self,
        (src, src_stride): (&[u8], usize),
        (refs, ref_stride): (&[u8], usize),
        cols: usize,
        out: &mut [[u32; WAYS]],
    ) {
        let rows = out.len() / cols.max(1);
        if !grid_fits((src, src_stride), (refs, ref_stride), cols, rows) {
            out.fill([u32::MAX; WAYS]);
            return;
        }
        if cols == 8
            && splot_recon::encode_v4::motion::sad8x8_x4_v4(
                self.backend,
                src,
                src_stride,
                refs,
                ref_stride,
                cols,
                out,
            )
        {
            return;
        }
        let simd = self.simd;
        let strides = (src_stride, ref_stride);
        let (mut x, mut y) = (0usize, 0);
        while y < rows {
            if cols >= 4 {
                x = x.min(cols - 4);
            }
            let at = (
                &src[8 * (y * src_stride + x)..],
                &refs[8 * (y * ref_stride + x)..],
            );
            let out = &mut out[y * cols + x..];
            if cols == 2 && y + 2 <= rows {
                out[..4].copy_from_slice(&four_blocks(
                    simd,
                    at,
                    strides,
                    (16, 16),
                    #[inline(always)]
                    |row, stride| bytes16x2(simd, row, 8 * stride),
                ));
                y += 2;
            } else if cols >= 4 {
                out[..4].copy_from_slice(&four_blocks(
                    simd,
                    at,
                    strides,
                    (8, 32),
                    #[inline(always)]
                    |row, _| u8x32::load_array_ref(simd, &row.as_chunks().0[0]),
                ));
                x += 4;
            } else {
                out[0] = block_sads(simd, (at.0, src_stride), (at.1, ref_stride), [0, 1, 2, 3]);
                x += 1;
            }
            if x == cols {
                (x, y) = (0, y + 1);
            }
        }
    }
}

/// The SADs at [`WAYS`] offsets of four 8x8 blocks in `rows` rows of `width`
/// bytes. `load` gives a row of each block: with two columns these are the rows
/// `r` and `r + 8`.
///
/// At the end `left` and `right` hold the 16-bit sums of two offsets each, side
/// by side, once for each half of the columns of a block.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn four_blocks<S: Simd>(
    simd: S,
    (src, refs): (&[u8], &[u8]),
    (ss, rs): (usize, usize),
    (rows, width): (usize, usize),
    load: impl Fn(&[u8], usize) -> u8x32<S>,
) -> [[u32; WAYS]; 4] {
    let src = window(src, ss, rows, width);
    let refs = window(refs, rs, rows, width + WAYS - 1);
    let mut sums = [u16x16::splat(simd, 0); WAYS];
    let mut add_row = {
        #[inline(always)]
        |y: usize| {
            let a = load(&src[y * ss..], ss);
            let row = window(&refs[y * rs..], rs, rows - 7, width + WAYS - 1);
            for (x, sum) in sums.iter_mut().enumerate() {
                *sum += group_sads(simd, a, load(&row[x..], rs));
            }
        }
    };
    add_row(0);
    add_row(1);
    add_row(2);
    add_row(3);
    add_row(4);
    add_row(5);
    add_row(6);
    add_row(7);
    let words = {
        #[inline(always)]
        |sum: u16x16<S>| pair_groups(simd, sum).bitcast::<u64x4<S>>()
    };
    let [s0, s1, s2, s3] = sums;
    let left = words(s0) | (words(s1) << 16);
    let right = words(s2) | (words(s3) << 16);
    let fold = {
        #[inline(always)]
        |pair: u64x4<S>| pair + (pair >> 32)
    };
    let low = u64x4::splat(simd, u64::from(u32::MAX));
    let lanes = (fold(left) & low) | (fold(right) << 32);
    let (upper, lower) = lanes.bitcast::<u16x16<S>>().widen();
    let mut out = [[0; WAYS]; 4];
    for (out, sums) in out.as_chunks_mut::<2>().0.iter_mut().zip([upper, lower]) {
        sums.store_slice(out.as_flattened_mut());
    }
    out
}

#[inline]
pub(super) fn load8<S: Simd, T: ReconSample>(simd: S, row: &[T]) -> u16x8<S> {
    if let Some(words) = T::u16_slice(row) {
        return u16x8::from_slice(simd, &words[..8]);
    }
    let bytes = T::u8_slice(row).unwrap_or_default().as_chunks().0[0];
    u64x2::load_array(simd, [u64::from_le_bytes(bytes), 0])
        .bitcast::<u8x16<_>>()
        .widen()
        .0
}

/// SADs for complete 8×8 motion blocks at horizontal sample offsets.
#[inline]
pub(crate) fn sad8x8<T: ReconSample, const N: usize>(
    backend: Option<SimdBackend>,
    source: (&[T], usize),
    reference: (&[T], usize),
    offsets: [usize; N],
) -> [u32; N] {
    super::encode_simd!(backend, simd => block_sads(simd, source, reference, offsets))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn block_sads<S: Simd, T: ReconSample, const N: usize>(
    simd: S,
    source: (&[T], usize),
    reference: (&[T], usize),
    offsets: [usize; N],
) -> [u32; N] {
    let mut out = [0; N];
    fill_sads(simd, source, reference, offsets.into_iter(), &mut out);
    out
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn fill_sads<S: Simd, T: ReconSample>(
    simd: S,
    (src, ss): (&[T], usize),
    (refs, rs): (&[T], usize),
    offsets: impl Iterator<Item = usize>,
    out: &mut [u32],
) {
    let src = window(src, ss, 8, 8);
    if let (Some(src), Some(refs)) = (T::u8_slice(src), T::u8_slice(refs)) {
        let source = [bytes8x4(simd, src, ss), bytes8x4(simd, &src[4 * ss..], ss)];
        for (x, dst) in offsets.zip(out) {
            let block = window(&refs[x..], rs, 8, 8);
            *dst = byte_sad(
                simd,
                &[
                    [source[0], bytes8x4(simd, block, rs)],
                    [source[1], bytes8x4(simd, &block[4 * rs..], rs)],
                ],
            )
            .reduce_sum();
        }
        return;
    }
    let rows = {
        #[inline(always)]
        |block: &[T], stride: usize| {
            let pair = {
                #[inline(always)]
                |y: usize| load8x2(simd, &block[2 * y * stride..], stride)
            };
            [pair(0), pair(1), pair(2), pair(3)]
        }
    };
    let source = rows(src, ss);
    for (x, dst) in offsets.zip(out) {
        let mut sum = u32x8::splat(simd, 0);
        for (a, b) in source
            .into_iter()
            .zip(rows(window(&refs[x..], rs, 8, 8), rs))
        {
            sum += sample_sad(a, b);
        }
        *dst = sum.reduce_sum();
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn nine_sads<S: Simd>(
    simd: S,
    source: (&[u8], usize),
    reference: (&[u8], usize),
) -> [u32; 9] {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        let mut out = [0; 9];
        byte_offsets::<8, 8>(t, source, reference, &mut out);
        return out;
    }
    block_sads(simd, source, reference, [0, 1, 2, 3, 4, 5, 6, 7, 8])
}

/// The fewest offsets that `byte_offsets` takes for bytes `width` samples wide.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn least_offsets(width: usize) -> usize {
    if cfg!(target_arch = "aarch64") {
        if width == 4 { 8 } else { 16 }
    } else if width == 4 {
        13
    } else {
        9
    }
}

/// Pack two offsets into separate 16-byte SAD groups. For three to five
/// offsets this costs less than crossing a target-feature boundary.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn short_4x4<S: Simd>(
    simd: S,
    (src, ss): (&[u8], usize),
    (refs, rs): (&[u8], usize),
    out: &mut [u32],
) -> bool {
    if ss > 1 << 24 || rs > 1 << 24 || src.len() < 3 * ss + 4 || refs.len() < 3 * rs + 8 {
        return false;
    }
    let src = &src[..3 * ss + 4];
    let refs = &refs[..3 * rs + 8];
    let val = |i: usize| u32::from_le_bytes(src[i * ss..].as_chunks().0[0]);
    let block = u32x4::load_array(simd, [val(0), val(1), val(2), val(3)]);
    let source = simd.combine_u32x4(block, block).bitcast::<u8x32<_>>();
    let rows = bytes8x4(simd, refs, rs).bitcast::<u64x4<_>>();
    let pair = |a: u32, b: u32| {
        let p = (rows >> a).narrow(rows >> b).bitcast();
        let (lo, hi) = byte_sad(simd, &[[source, p]]).split();
        [lo.reduce_sum(), hi.reduce_sum()]
    };
    let [a, b] = pair(0, 8);
    let [c, d] = pair(16, 24);
    match out.len() {
        3 => out.as_chunks_mut().0[0] = [a, b, c],
        4 => out.as_chunks_mut().0[0] = [a, b, c, d],
        _ => out.as_chunks_mut().0[0] = [a, b, c, d, pair(32, 32)[0]],
    }
    true
}

/// The SADs of a byte block at `out.len()` consecutive horizontal offsets;
/// `false`, with `out` as it was, for a block, a count or a CPU without a
/// kernel that compares offsets together.
#[expect(clippy::inline_always, reason = "inline the SAD offset dispatch")]
#[inline(always)]
pub(super) fn sad_offsets(
    backend: Option<SimdBackend>,
    src: (&[u8], usize),
    refs: (&[u8], usize),
    dims: BlockDims,
    out: &mut [u32],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let size = (dims.width(), dims.height());
        if size == (4, 4) && (3..=5).contains(&out.len()) {
            if let Some(simd) = fearless_simd::Level::baseline().as_sse2() {
                return short_4x4(simd, src, refs, out);
            }
            return false;
        }
        if out.len() < least_offsets(size.0) {
            return false;
        }
        if let Some(v4) = backend.and_then(SimdBackend::avx512_v4) {
            return splot_recon::encode_v4::motion::sad_offsets_v4(v4, src, refs, size, out);
        }
        super::encode_simd!(backend, simd=> {
            let Some(t) = simd.level().as_avx2() else {
                return false;
            };
            match size {
                (4, 4) => byte_offsets::<4, 4>(t, src, refs, out),
                (4, 8) => byte_offsets::<4, 8>(t, src, refs, out),
                (4, 16) => byte_offsets::<4, 16>(t, src, refs, out),
                (4, 32) => byte_offsets::<4, 32>(t, src, refs, out),
                (8, 4) => byte_offsets::<8, 4>(t, src, refs, out),
                (8, 8) => byte_offsets::<8, 8>(t, src, refs, out),
                (8, 16) => byte_offsets::<8, 16>(t, src, refs, out),
                (16, 4) => byte_offsets::<16, 4>(t, src, refs, out),
                (16, 8) => byte_offsets::<16, 8>(t, src, refs, out),
                (32, 4) => byte_offsets::<32, 4>(t, src, refs, out),
                _ => return false,
            }
            true
        })
    }
    #[cfg(target_arch = "aarch64")]
    {
        let size = (dims.width(), dims.height());
        if size == (4, 4) && (3..=5).contains(&out.len()) {
            if let Some(simd) = fearless_simd::Level::baseline().as_neon() {
                return short_4x4(simd, src, refs, out);
            }
            return false;
        }
        if out.len() < least_offsets(size.0) {
            return false;
        }
        super::encode_simd!(backend, simd => {
            let Some(t) = simd.level().as_neon() else {
                return false;
            };
            match size {
                (4, 4) => byte_offsets_w4::<4>(t, src, refs, out),
                (4, 8) => byte_offsets_w4::<8>(t, src, refs, out),
                (4, 16) => byte_offsets_w4::<16>(t, src, refs, out),
                (4, 32) => byte_offsets_w4::<32>(t, src, refs, out),
                (8, 4) => byte_offsets_w8::<8, 4>(t, src, refs, out),
                (8, 8) => byte_offsets_w8::<8, 8>(t, src, refs, out),
                (8, 16) => byte_offsets_w8::<8, 16>(t, src, refs, out),
                (16, 4) => byte_offsets_w8::<16, 4>(t, src, refs, out),
                (16, 8) => byte_offsets_w8::<16, 8>(t, src, refs, out),
                (32, 4) => byte_offsets_w8::<32, 4>(t, src, refs, out),
                _ => return false,
            }
            true
        })
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (backend, src, refs, dims, out);
        false
    }
}

#[inline]
pub(super) fn sad8x8_row<T: ReconSample>(
    backend: Option<SimdBackend>,
    source: (&[T], usize),
    reference: (&[T], usize),
    out: &mut [u32],
) {
    super::encode_simd!(backend, simd => fill_sads(simd, source, reference, 0..out.len(), out));
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Each 128-bit lane compares two groups of four bytes of a row at eight
    /// consecutive offsets. The groups of a block 4 samples wide are the same
    /// samples, four offsets apart. An eight-byte SAD on the upper halves
    /// supplies the last offset.
    #[inline]
    fn byte_offsets<const W: usize, const H: usize>(
        t: Avx2,
        source: (&[u8], usize),
        reference: (&[u8], usize),
        out: &mut [u32],
    ) {
        use core::arch::x86_64::*;
        use fearless_simd::SimdInto as _;
        let ((src, ss), (refs, rs)) = (source, reference);
        let src = window(src, ss, H, W);
        const { assert!(W * H <= 256 && W.div_ceil(8) * H <= 32) };
        let cols = W.div_ceil(8);
        let mut rows = [_mm256_setzero_si256(); 16];
        for (i, pair) in rows[..cols * H / 2].iter_mut().enumerate() {
            let group = |y: usize| {
                let row = &src[y * ss + i % cols * 8..];
                if W == 4 {
                    _mm_set1_epi32(i32::from_le_bytes(row.as_chunks().0[0]))
                } else {
                    _mm_set1_epi64x(i64::from_le_bytes(row.as_chunks().0[0]))
                }
            };
            let y = i / cols * 2;
            *pair = _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(group(y)), group(y + 1));
        }
        let costs = |sums: __m256i| -> u32x8<_> {
            let (lo, hi) = (
                _mm256_castsi256_si128(sums),
                _mm256_extracti128_si256::<1>(sums),
            );
            _mm256_cvtepu16_epi32(_mm_add_epi16(lo, hi)).simd_into(t)
        };
        let last = out.len() - least_offsets(W);
        let mut x = 0;
        loop {
            let block = window(&refs[x..], rs, H, cols * 8 + 8);
            let mut sums = [_mm256_setzero_si256(); 2];
            let mut end = _mm256_setzero_si256();
            for (i, &a) in rows[..cols * H / 2].iter().enumerate() {
                let group =
                    |y: usize| u8x16::from_slice(t, &block[y * rs + i % cols * 8..][..16]).into();
                let y = i / cols * 2;
                let b =
                    _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(group(y)), group(y + 1));
                sums[0] = _mm256_add_epi16(sums[0], _mm256_mpsadbw_epu8::<0>(b, a));
                sums[1] = _mm256_add_epi16(sums[1], _mm256_mpsadbw_epu8::<0x2d>(b, a));
                if x == last {
                    end = _mm256_add_epi64(end, _mm256_sad_epu8(a, b));
                }
            }
            if W == 4 {
                costs(sums[0]).store_slice(&mut out[x..x + 8]);
                costs(sums[1]).store_slice(&mut out[x + 4..x + 12]);
            } else {
                costs(_mm256_add_epi16(sums[0], sums[1])).store_slice(&mut out[x..x + 8]);
            }
            if x == last {
                let tail = _mm_add_epi64(
                    _mm256_castsi256_si128(end),
                    _mm256_extracti128_si256::<1>(end),
                );
                let tail = _mm_extract_epi32::<2>(tail) as u32;
                if W == 4 {
                    out[x + 12] = tail - out[x + 8];
                } else {
                    out[x + 8] = tail;
                }
                break;
            }
            x = (x + if W == 4 { 12 } else { 8 }).min(last);
        }
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    /// Four-wide byte SADs across 16 consecutive horizontal offsets per pass
    /// (or 8 for `8..=15` offsets). Each 16-byte register compares 4 offsets
    /// simultaneously using `uabd.16b` and `uadalp.8h`.
    #[inline]
    fn byte_offsets_w4<const H: usize>(
        t: Neon,
        source: (&[u8], usize),
        reference: (&[u8], usize),
        out: &mut [u32],
    ) {
        use core::arch::aarch64::*;
        use fearless_simd::SimdInto as _;
        const { assert!(H <= 32 && H.is_multiple_of(4)) };
        let ((src, ss), (refs, rs)) = (source, reference);
        let src = window(src, ss, H, 4);
        if out.len() >= 16 {
            let last = out.len() - 16;
            let mut x = 0;
            loop {
                let block = window(&refs[x..], rs, H, 19);
                let mut acc = [vdupq_n_u16(0); 4];
                for y in 0..H {
                    let s = vreinterpretq_u8_u32(vdupq_n_u32(u32::from_le_bytes(
                        src[y * ss..].as_chunks().0[0],
                    )));
                    let row = &block[y * rs..][..19];
                    for (k, sum) in acc.iter_mut().enumerate() {
                        let r = u8x16::load_array_ref(t, &row[k..].as_chunks().0[0]).into();
                        *sum = vpadalq_u8(*sum, vabdq_u8(s, r));
                    }
                }
                let [p0, p1, p2, p3] = acc.map(|a| vpaddlq_u16(a));
                let t0 = vtrn1q_u32(p0, p1);
                let t1 = vtrn2q_u32(p0, p1);
                let t2 = vtrn1q_u32(p2, p3);
                let t3 = vtrn2q_u32(p2, p3);
                let [u0, u1, u2, u3] = [t0, t1, t2, t3].map(|v| vreinterpretq_u64_u32(v));
                let outs: [u32x4<_>; 4] = [
                    vreinterpretq_u32_u64(vtrn1q_u64(u0, u2)).simd_into(t),
                    vreinterpretq_u32_u64(vtrn1q_u64(u1, u3)).simd_into(t),
                    vreinterpretq_u32_u64(vtrn2q_u64(u0, u2)).simd_into(t),
                    vreinterpretq_u32_u64(vtrn2q_u64(u1, u3)).simd_into(t),
                ];
                for (dst, v) in out[x..x + 16].as_chunks_mut::<4>().0.iter_mut().zip(outs) {
                    v.store_array(dst);
                }
                if x == last {
                    break;
                }
                x = (x + 16).min(last);
            }
            return;
        }
        let last = out.len() - 8;
        let mut x = 0;
        loop {
            let block = window(&refs[x..], rs, H, 11);
            let mut acc = [vdupq_n_u16(0); 4];
            for y in (0..H).step_by(2) {
                let s0 = u32::from_le_bytes(src[y * ss..].as_chunks().0[0]);
                let s1 = u32::from_le_bytes(src[(y + 1) * ss..].as_chunks().0[0]);
                let s = vreinterpretq_u8_u32(u32x4::load_array(t, [s0, s0, s1, s1]).into());
                let r0 = &block[y * rs..][..11];
                let r1 = &block[(y + 1) * rs..][..11];
                for (k, sum) in acc.iter_mut().enumerate() {
                    let lo = u64::from_le_bytes(r0[k..].as_chunks().0[0]);
                    let hi = u64::from_le_bytes(r1[k..].as_chunks().0[0]);
                    let r = vreinterpretq_u8_u64(u64x2::load_array(t, [lo, hi]).into());
                    *sum = vpadalq_u8(*sum, vabdq_u8(s, r));
                }
            }
            let [p0, p1, p2, p3] = acc.map(|a| {
                let p = vpaddlq_u16(a);
                vadd_u32(vget_low_u32(p), vget_high_u32(p))
            });
            let lo = vtrn1q_u32(vcombine_u32(p0, p2), vcombine_u32(p1, p3));
            let hi = vtrn2q_u32(vcombine_u32(p0, p2), vcombine_u32(p1, p3));
            let lo: u32x4<_> = lo.simd_into(t);
            let hi: u32x4<_> = hi.simd_into(t);
            lo.store_slice(&mut out[x..x + 4]);
            hi.store_slice(&mut out[x + 4..x + 8]);
            if x == last {
                break;
            }
            x = last;
        }
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    /// Multi-offset byte SADs for blocks `W` in `{8, 16, 32}` wide: 16 offsets
    /// per pass via duplicated 8-byte source rows when `out.len() >= 16`.
    #[inline]
    fn byte_offsets_w8<const W: usize, const H: usize>(
        t: Neon,
        source: (&[u8], usize),
        reference: (&[u8], usize),
        out: &mut [u32],
    ) {
        use core::arch::aarch64::*;
        use fearless_simd::SimdInto as _;
        const { assert!(W.is_multiple_of(8) && W * H <= 128) };
        let ((src, ss), (refs, rs)) = (source, reference);
        let cols = W / 8;
        let src = window(src, ss, H, W);
        let last = out.len() - 16;
        let mut x = 0;
        loop {
            let block = window(&refs[x..], rs, H, W + 15);
            let mut acc = [vdupq_n_u16(0); 8];
            for y in 0..H {
                for c in 0..cols {
                    let s = vreinterpretq_u8_u64(vdupq_n_u64(u64::from_le_bytes(
                        src[y * ss + c * 8..].as_chunks().0[0],
                    )));
                    let row = &block[y * rs + c * 8..][..23];
                    for (k, sum) in acc.iter_mut().enumerate() {
                        let r = u8x16::load_array_ref(t, &row[k..].as_chunks().0[0]).into();
                        *sum = vpadalq_u8(*sum, vabdq_u8(s, r));
                    }
                }
            }
            let p = acc.map(|a| vpaddlq_u16(a));
            let q01 = vpaddq_u32(p[0], p[1]);
            let q23 = vpaddq_u32(p[2], p[3]);
            let q45 = vpaddq_u32(p[4], p[5]);
            let q67 = vpaddq_u32(p[6], p[7]);
            let outs: [u32x4<_>; 4] = [
                vuzp1q_u32(q01, q23).simd_into(t),
                vuzp1q_u32(q45, q67).simd_into(t),
                vuzp2q_u32(q01, q23).simd_into(t),
                vuzp2q_u32(q45, q67).simd_into(t),
            ];
            for (dst, v) in out[x..x + 16].as_chunks_mut::<4>().0.iter_mut().zip(outs) {
                v.store_array(dst);
            }
            if x == last {
                break;
            }
            x = (x + 16).min(last);
        }
    }
);

/// `out[i]`: the wrapping sum of each 2x2 group of a `cols`-wide grid of
/// `input`, for the `(cols / 2) x (rows / 2)` groups that `out` holds.
#[cfg(test)]
pub(super) fn sad_quads_scalar(input: &[[u32; WAYS]], cols: usize, out: &mut [[u32; WAYS]]) {
    let (half_cols, half_rows) = (cols / 2, input.len() / cols.max(1) / 2);
    for (index, sum) in out.iter_mut().enumerate().take(half_cols * half_rows) {
        let at = index / half_cols * 2 * cols + index % half_cols * 2;
        *sum = core::array::from_fn(|lane| {
            [at, at + 1, at + cols, at + cols + 1]
                .iter()
                .fold(0u32, |sum, &i| sum.wrapping_add(input[i][lane]))
        });
    }
}

impl<S: Simd> Grid<S> {
    /// [`sad_quads_scalar`] in [`WAYS`] `u32` lanes.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(crate) fn sad_quads(
        self,
        mut input: &[[u32; WAYS]],
        cols: usize,
        mut out: &mut [[u32; WAYS]],
    ) {
        let half_cols = cols / 2;
        let simd = self.simd;
        while half_cols > 0
            && !out.is_empty()
            && let Some((rows, next)) = input.split_at_checked(2 * cols)
        {
            let len = half_cols.min(out.len());
            let (sums, rest) = core::mem::take(&mut out).split_at_mut(len);
            let (upper, lower) = rows.split_at(cols);
            let pairs = upper
                .as_chunks::<2>()
                .0
                .iter()
                .zip(lower.as_chunks::<2>().0);
            for (sum, (upper, lower)) in sums.iter_mut().zip(pairs) {
                let load = |pair: &[[u32; WAYS]; 2]| u32x8::from_slice(simd, pair.as_flattened());
                let (left, right) = (load(upper) + load(lower)).split();
                *sum = *(left + right);
            }
            (input, out) = (next, rest);
        }
    }
}

/// Moves each `best` to the first lane of its `sads` that scores below it;
/// lane `l` is the vector `mv + [l, 0]`.
#[cfg(test)]
pub(super) fn keep_best_scalar(sads: &[[u32; WAYS]], mv: [i16; 2], best: &mut [Motion]) {
    for (sads, best) in sads.iter().zip(best) {
        for (lane, &sad) in sads.iter().enumerate() {
            if sad < best.sad {
                *best = Motion {
                    sad,
                    mv: [mv[0].wrapping_add(lane as i16), mv[1]],
                };
            }
        }
    }
}

impl<S: Simd> Grid<S> {
    /// [`keep_best_scalar`] with a lane minimum per block.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(crate) fn keep_best(self, sads: &[[u32; WAYS]], mv: [i16; 2], best: &mut [Motion]) {
        let simd = self.simd;
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = simd.level().as_neon() {
            use core::arch::aarch64::{uint32x4_t, vceqq_u32, vdupq_n_u32, vminvq_u32, vornq_u32};
            fearless_simd::kernel!(
                #[inline]
                fn min_u32(_t: Neon, s: uint32x4_t) -> u32 {
                    vminvq_u32(s)
                }
            );
            fearless_simd::kernel!(
                #[inline]
                fn first_min_lane(_t: Neon, s: uint32x4_t, min: u32, idx: uint32x4_t) -> i16 {
                    let eq = vceqq_u32(s, vdupq_n_u32(min));
                    vminvq_u32(vornq_u32(idx, eq)) as i16
                }
            );
            let idx: uint32x4_t = u32x4::load_array(simd, [0, 1, 2, 3]).into();
            for (sads, best) in sads.iter().zip(best.iter_mut()) {
                let s: uint32x4_t = u32x4::load_array_ref(simd, sads).into();
                let min = min_u32(t, s);
                if min < best.sad {
                    let lane = first_min_lane(t, s, min, idx);
                    *best = Motion {
                        sad: min,
                        mv: [mv[0].wrapping_add(lane), mv[1]],
                    };
                }
            }
            return;
        }
        for (sads, best) in sads.iter().zip(best.iter_mut()) {
            let sads = u32x4::load_array_ref(simd, sads);
            let select = || {
                #[cfg(target_arch = "x86_64")]
                if let Some(t) = simd.level().as_avx2() {
                    use core::arch::x86_64::*;
                    fearless_simd::kernel!(
                        /// Keep the minimum broadcast so a single equality mask preserves the first lane on ties.
                        #[inline]
                        fn best_lane(_t: Avx2, s: __m128i) -> (u32, i16) {
                            let m = _mm_min_epu32(s, _mm_shuffle_epi32::<0x4e>(s));
                            let low = _mm_min_epu32(m, _mm_shuffle_epi32::<0xb1>(m));
                            let lanes = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(s, low)));
                            (_mm_cvtsi128_si32(low) as u32, lanes.trailing_zeros() as i16)
                        }
                    );
                    return best_lane(t, sads.into());
                }
                let min = sads.reduce_min();
                (min, sads.simd_eq(min).to_bitmask().trailing_zeros() as i16)
            };
            let (min, lane) = select();
            if min < best.sad {
                *best = Motion {
                    sad: min,
                    mv: [mv[0].wrapping_add(lane), mv[1]],
                };
            }
        }
    }
}

/// Loads the samples of `row` from `x`; its last sample fills the lanes past the end.
#[expect(
    clippy::inline_always,
    reason = "keeps the load in the caller's target-feature scope"
)]
#[inline(always)]
fn load_extended<T: Copy, V, const N: usize>(
    row: &[T],
    x: usize,
    load: impl Fn(&[T; N]) -> V,
) -> V {
    let src = &row[x.min(row.len())..];
    if let Some(group) = src.first_chunk() {
        load(group)
    } else {
        let mut buf = [row[row.len() - 1]; N];
        copy_short(&mut buf[..src.len()], src);
        load(&buf)
    }
}

#[inline]
fn luma16<S: Simd, T: ReconSample>(simd: S, row: &[T], x: usize, shift: u32) -> u8x16<S> {
    if shift == 0
        && let Some(bytes) = T::u8_slice(row)
    {
        return load_extended(
            bytes,
            x,
            #[inline(always)]
            |group| u8x16::load_array_ref(simd, group),
        );
    }
    let samples = load_extended(
        row,
        x,
        #[inline(always)]
        |group| T::lanes(simd, group),
    );
    let (lo, hi) = (samples >> shift).split();
    lo.narrow(hi)
}

/// `row >> shift`, which must fit 8 bits, extended by its last sample.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn luma_row<S: Simd, T: ReconSample>(simd: S, row: &[T], shift: u32, out: &mut [u8]) {
    debug_assert!(out.len().is_multiple_of(16));
    let full_width = row.len().min(out.len()) / 16 * 16;
    let (full, tail) = out.split_at_mut(full_width);
    for (src, dst) in row
        .as_chunks::<16>()
        .0
        .iter()
        .zip(full.as_chunks_mut::<16>().0)
    {
        let (lo, hi) = (T::lanes(simd, src) >> shift).split();
        lo.narrow(hi).store_array(dst);
    }
    for (i, dst) in tail.chunks_exact_mut(16).enumerate() {
        luma16(simd, row, full_width + 16 * i, shift).store_slice(dst);
    }
}

/// [`half_row`] one sample at a time.
#[cfg(test)]
pub(crate) fn half_row_scalar<T: ReconSample>(top: &[T], bottom: &[T], out: &mut [T]) {
    for (i, out) in out.iter_mut().enumerate() {
        let pair = |row: &[T]| {
            let at = |x: usize| row[x.min(row.len() - 1)].to_u16();
            at(2 * i) + at(2 * i + 1)
        };
        *out = T::try_from_u16((pair(top) + pair(bottom) + 2) / 4).unwrap();
    }
}

/// Rounded 2×2 means of `top` and `bottom`, each extended by its last sample.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn half_row<S: Simd, T: ReconSample>(simd: S, top: &[T], bottom: &[T], out: &mut [T]) {
    let means = {
        #[inline(always)]
        |a: &[T; 32], b: &[T; 32]| {
            let sums = if let (Some(a), Some(b)) = (T::u8_slice(a), T::u8_slice(b)) {
                let (a, b) = (u8x32::from_slice(simd, a), u8x32::from_slice(simd, b));
                a.pairwise_widening_add() + b.pairwise_widening_add()
            } else {
                let columns = lanes32(simd, a) + lanes32(simd, b);
                let sums = columns
                    .cast_signed()
                    .pairwise_widening_add()
                    .cast_unsigned();
                let (lo, hi) = sums.split();
                lo.relaxed_narrow(hi)
            };
            (sums + 2) >> 2
        }
    };
    let groups = top.as_chunks().0.iter().zip(bottom.as_chunks().0);
    let full = groups.len().min(out.len() / 16);
    for ((a, b), out) in groups.zip(out.as_chunks_mut().0) {
        store16(means(a, b), out);
    }
    for x in (16 * full..out.len()).step_by(16) {
        let x = x.min(out.len().saturating_sub(16));
        let means = load_extended(
            top,
            2 * x,
            #[inline(always)]
            |a| {
                load_extended(
                    bottom,
                    2 * x,
                    #[inline(always)]
                    |b| means(a, b),
                )
            },
        );
        let mut group = [T::default(); 16];
        store16(means, &mut group);
        let len = (out.len() - x).min(16);
        copy_short(&mut out[x..][..len], &group[..len]);
    }
}

/// Stores `values`, which fit `T`, in `out`.
#[expect(
    clippy::inline_always,
    reason = "keeps the store in the caller's target-feature scope"
)]
#[inline(always)]
pub(crate) fn store16<S: Simd, T: ReconSample>(values: u16x16<S>, out: &mut [T; 16]) {
    if let Some(words) = T::u16_slice_mut(out) {
        values.store_slice(words);
    } else if let Some(bytes) = T::u8_slice_mut(out) {
        let (lo, hi) = values.split();
        lo.relaxed_narrow(hi).store_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, test_rows, test_samples};
    use proptest::prelude::*;

    use super::*;

    /// Every row length around the vectors, both depths, an 8-bit row as
    /// `u8` and as `u16`, and an output past the last sample.
    #[test]
    fn luma_rows_match_scalar() {
        for (bits, shift) in [(8, 0), (10, 2)] {
            for len in 1..=100 {
                let row = test_samples(len, bits, 5);
                let full: Vec<u8> = (0..112)
                    .map(|x| (row[x.min(len - 1)] >> shift) as u8)
                    .collect();
                let mut out = [0; 112];
                encode_simd!(s => luma_row(s, &row, shift, &mut out));
                assert_eq!(out[..], full, "{bits}-bit, {len}");
                if bits == 8 {
                    encode_simd!(s => luma_row(s, &bytes(&row), shift, &mut out));
                    assert_eq!(out[..], full, "bytes, {len}");
                }
            }
        }
    }

    fn check_half_rows<T: ReconSample + PartialEq>() {
        for len in 1..=100usize {
            for [top, bottom] in test_rows::<T, 2>(len) {
                for halved in [len / 2, len.div_ceil(2), 64] {
                    let mut rows = [(); 2].map(|()| vec![T::default(); halved + GUARDS]);
                    encode_simd!(s => half_row(s, &top, &bottom, &mut rows[0][..halved]));
                    half_row_scalar(&top, &bottom, &mut rows[1][..halved]);
                    assert!(rows[0] == rows[1], "{len} to {halved} {}", T::TYPE_NAME);
                }
            }
        }
    }

    /// Odd and even rows into outputs that end in and past them.
    #[test]
    fn half_rows_match_scalar() {
        check_half_rows::<u8>();
        check_half_rows::<u16>();
    }

    fn bound<S: Simd>(simd: S) -> Grid<S> {
        Grid {
            simd,
            backend: crate::simd_backend(),
        }
    }

    proptest! {
        /// Different strides through eight columns, with each input also one sample short.
        #[test]
        fn sads_match_scalar(
            (cols, rows, src_stride, ref_stride) in (1usize..=8, 1usize..4, 0usize..5, 0usize..9),
            seed in prop::collection::vec(any::<u8>(), 4096),
            short in 0u8..3,
        ) {
            let src_stride = cols * 8 + src_stride;
            let ref_stride = cols * 8 + WAYS - 1 + ref_stride;
            let mut src: Vec<u8> = seed.iter().take(rows * 8 * src_stride).copied().collect();
            let mut refs: Vec<u8> =
                seed.iter().rev().map(|s| s.wrapping_mul(7) ^ 0x5a).take(rows * 8 * ref_stride).collect();
            match short {
                1 => src.truncate((rows * 8 - 1) * src_stride + cols * 8 - 1),
                2 => refs.truncate((rows * 8 - 1) * ref_stride + cols * 8 + WAYS - 2),
                _ => {}
            }
            let (mut scalar, mut simd) = (vec![[1; WAYS]; cols * rows], vec![[2; WAYS]; cols * rows]);
            sad8x8_x4_scalar((&src, src_stride), (&refs, ref_stride), cols, &mut scalar);
            encode_simd!(s => bound(s).sad8x8_x4((&src, src_stride), (&refs, ref_stride), cols, &mut simd));
            if short == 0 {
                let high = |v: &[u8]| v.iter().map(|&x| u16::from(x) * 4).collect::<Vec<_>>();
                let (s, r) = (high(&src), high(&refs));
                let (a, b) = ((s.as_slice(), src_stride), (r.as_slice(), ref_stride));
                let [left, centre, right, _] = scalar[0].map(|sad| sad * 4);
                prop_assert_eq!(sad8x8(crate::simd_backend(), a, b, [0, 2]), [left, right]);
                prop_assert_eq!(sad8x8(crate::simd_backend(), a, b, [0, 1, 2]), [left, centre, right]);
                let bytes = sad8x8(crate::simd_backend(), (&src, src_stride), (&refs, ref_stride), [0, 1, 2]);
                prop_assert_eq!(bytes.map(|sad| sad * 4), [left, centre, right]);
            }
            prop_assert_eq!(&scalar, &simd);
            prop_assert_eq!(short > 0, scalar.iter().all(|sads| *sads == [u32::MAX; WAYS]));
        }

        /// Odd grid sides, short outputs, and sums that wrap.
        #[test]
        fn quads_and_best_match_scalar(
            cols in 1usize..7,
            values in prop::collection::vec(
                prop_oneof![3 => 0u32..20_000, 1 => any::<u32>()].prop_map(|v| [v, v / 3, v ^ 0x55, v.rotate_left(3)]),
                0..49,
            ),
            prior in prop::collection::vec(prop_oneof![Just(u32::MAX), 0u32..30_000], 0..30),
            mv in any::<[i16; 2]>(),
        ) {
            let mut scalar = vec![[7; WAYS]; values.len() / 3];
            let mut simd = scalar.clone();
            sad_quads_scalar(&values, cols, &mut scalar);
            encode_simd!(s => bound(s).sad_quads(&values, cols, &mut simd));
            prop_assert_eq!(scalar, simd);
            let mut scalar: Vec<Motion> = prior.iter().map(|&sad| Motion { sad, mv: [3, -4] }).collect();
            let mut simd = scalar.clone();
            keep_best_scalar(&values, mv, &mut scalar);
            encode_simd!(s => bound(s).keep_best(&values, mv, &mut simd));
            prop_assert_eq!(scalar, simd);
        }
    }

    #[test]
    fn maximum_motion_sad_fits() {
        let sads = sad8x8(
            crate::simd_backend(),
            (&[0u16; 64], 8),
            (&[1023; 80], 10),
            [0, 2],
        );
        assert_eq!(sads, [64 * 1023; 2]);
        let sads = sad8x8(
            crate::simd_backend(),
            (&[0u8; 64], 8),
            (&[255; 80], 10),
            [0, 1, 2],
        );
        assert_eq!(sads, [64 * 255; 3]);
        let mut grid = [[0; WAYS]; 5];
        encode_simd!(s => bound(s).sad8x8_x4((&[0; 320], 40), (&[255; 344], 43), 5, &mut grid));
        assert_eq!(grid, [[64 * 255; WAYS]; 5]);
    }

    #[test]
    fn lanes_are_horizontal_positions() {
        let stride = 16 + WAYS - 1;
        let refs: Vec<u8> = (0..8 * stride).map(|i| (i * 37 % 251) as u8).collect();
        let src: Vec<u8> = (0..8 * 16)
            .map(|i| refs[i / 16 * stride + i % 16 + 2])
            .collect();
        let mut sads = [[0; WAYS]; 2];
        encode_simd!(s => bound(s).sad8x8_x4((&src, 16), (&refs, stride), 2, &mut sads));
        assert!(
            sads.iter().all(|s| s[2] == 0 && s[0] > 0 && s[3] > 0),
            "{sads:?}"
        );
        let mut best = [Motion::NONE, Motion { sad: 0, mv: [9, 9] }];
        encode_simd!(s => bound(s).keep_best(&sads, [-1, 5], &mut best));
        assert_eq!(
            best,
            [Motion { sad: 0, mv: [1, 5] }, Motion { sad: 0, mv: [9, 9] }]
        );
        let mut half = [0; 3];
        encode_simd!(s => half_row(
            s,
            &[0u8, 1, 0, 1, 255, 255],
            &[0, 0, 1, 0, 255, 254],
            &mut half,
        ));
        assert_eq!(half, [0u8, 1, 255]);
    }
}
