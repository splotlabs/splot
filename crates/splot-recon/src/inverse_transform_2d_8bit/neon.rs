// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! NEON form of the `InverseTransformAdd` passes.

use core::arch::aarch64::*;

use fearless_simd::{Neon, SimdBase as _, SimdFrom as _, i16x8, i32x4, u8x16, u16x8};
use splot_tables::tables::transform_1d::{
    ADST_KERNEL4, ADST_KERNEL8, ADST_KERNEL16, DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16,
    DCT_KERNEL32, DDTX_KERNEL8, DDTX_KERNEL16, FDST_KERNEL4, FDST_KERNEL8, FDST_KERNEL16,
};

use super::{FlatDequant, InverseTransformAdd, InverseTransformAddScratch, bounds, identity_scale};
use crate::BitDepth;

#[macro_use]
mod rows;
#[macro_use]
mod columns;
mod blocks;

use crate::inverse_transform::InverseTransform1dType;
use crate::inverse_transform_2d::InverseTransform2dDim;
use blocks::{block4x4, block4x8, block8, block8x4};
use columns::{Columns, col_pass};
use rows::{row_pass, scaled};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(align(16))]
pub(super) struct Lanes([i16; 8]);

const fn table<const N: usize, const G: usize>(
    kernel: &[[i32; N]; N],
    reversed: bool,
) -> [[Lanes; G]; N] {
    assert!(8 * G >= N);
    let mut out = [[Lanes([0; 8]); G]; N];
    let mut j = 0;
    while j < N {
        let mut i = 0;
        while i < N {
            let v = kernel[j][if reversed { N - 1 - i } else { i }];
            assert!(v == v as i16 as i32);
            out[j][i / 8].0[i % 8] = v as i16;
            i += 1;
        }
        j += 1;
    }
    out
}

const fn odd<const N: usize, const H: usize, const G: usize>(
    kernel: &[[i32; N]; N],
) -> [[Lanes; G]; H] {
    assert!(2 * H == N && 8 * G >= H);
    let mut out = [[Lanes([0; 8]); G]; H];
    let mut m = 0;
    while m < H {
        let mut i = 0;
        while i < H {
            out[m][i / 8].0[i % 8] = kernel[2 * m + 1][i] as i16;
            i += 1;
        }
        m += 1;
    }
    out
}

const fn pairs<const N: usize, const H: usize, const G: usize>(
    kernel: &[[i32; N]; N],
) -> [[Lanes; G]; H] {
    assert!(2 * H == N && 8 * G == N);
    let mut out = [[Lanes([0; 8]); G]; H];
    let mut p = 0;
    while p < H {
        let mut i = 0;
        while i < H {
            out[p][i / 4].0[i % 4] = kernel[2 * p][i] as i16;
            out[p][i / 4].0[4 + i % 4] = kernel[2 * p + 1][i] as i16;
            i += 1;
        }
        p += 1;
    }
    out
}

const fn quads<const N: usize, const Q: usize, const G: usize>(
    kernel: &[[i32; N]; N],
    odd: usize,
) -> [[Lanes; G]; Q] {
    assert!(4 * Q == N && 4 * G == if odd == 0 { N / 4 } else { N / 2 });
    let mut out = [[Lanes([0; 8]); G]; Q];
    let mut q = 0;
    while q < Q {
        let mut i = 0;
        while i < 4 * G {
            out[q][i / 4].0[i % 4] = kernel[4 * q + odd][i] as i16;
            out[q][i / 4].0[4 + i % 4] = kernel[4 * q + 2 + odd][i] as i16;
            i += 1;
        }
        q += 1;
    }
    out
}

const fn even_rows_halve<const N: usize, const H: usize>(
    full: &[[i32; N]; N],
    half: &[[i32; H]; H],
) -> bool {
    let mut m = 0;
    while m < H {
        let mut i = 0;
        while i < H {
            if full[2 * m][i] != half[m][i] {
                return false;
            }
            i += 1;
        }
        m += 1;
    }
    true
}

const _: () = assert!(
    even_rows_halve(&DCT_KERNEL8, &DCT_KERNEL4)
        && even_rows_halve(&DCT_KERNEL16, &DCT_KERNEL8)
        && even_rows_halve(&DCT_KERNEL32, &DCT_KERNEL16)
);

static DCT4: [[Lanes; 1]; 4] = table(&DCT_KERNEL4, false);
static ADST4: [[Lanes; 1]; 4] = table(&ADST_KERNEL4, false);
static FDST4: [[Lanes; 1]; 4] = table(&FDST_KERNEL4, false);
static ADST8: [[Lanes; 1]; 8] = table(&ADST_KERNEL8, false);
static FDST8: [[Lanes; 1]; 8] = table(&FDST_KERNEL8, false);
static DDTX8: [[Lanes; 1]; 8] = table(&DDTX_KERNEL8, false);
static FDDT8: [[Lanes; 1]; 8] = table(&DDTX_KERNEL8, true);
static ADST16: [[Lanes; 2]; 16] = table(&ADST_KERNEL16, false);
static FDST16: [[Lanes; 2]; 16] = table(&FDST_KERNEL16, false);
static DDTX16: [[Lanes; 2]; 16] = table(&DDTX_KERNEL16, false);
static FDDT16: [[Lanes; 2]; 16] = table(&DDTX_KERNEL16, true);
static ODD8: [[Lanes; 1]; 4] = odd(&DCT_KERNEL8);
static ODD16: [[Lanes; 1]; 8] = odd(&DCT_KERNEL16);
static ODD32: [[Lanes; 2]; 16] = odd(&DCT_KERNEL32);
static COL8: [[Lanes; 1]; 4] = pairs(&DCT_KERNEL8);
static COL16: [[Lanes; 2]; 8] = pairs(&DCT_KERNEL16);
static COL32: [[Lanes; 4]; 16] = pairs(&DCT_KERNEL32);
static EVEN16: [[Lanes; 1]; 4] = quads(&DCT_KERNEL16, 0);
static ODD16C: [[Lanes; 2]; 4] = quads(&DCT_KERNEL16, 1);
static EVEN32: [[Lanes; 2]; 8] = quads(&DCT_KERNEL32, 0);
static ODD32C: [[Lanes; 4]; 8] = quads(&DCT_KERNEL32, 1);

type DctTables = (
    [[Lanes; 1]; 4],
    [[Lanes; 1]; 4],
    [[Lanes; 1]; 8],
    [[Lanes; 2]; 16],
);
static DCT_TABLES: DctTables = (DCT4, ODD8, ODD16, ODD32);

#[inline]
fn tables() -> &'static DctTables {
    core::hint::black_box(&DCT_TABLES)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Pass {
    Identity(i16),
    Four(&'static [[Lanes; 1]; 4]),
    Eight(&'static [[Lanes; 1]; 8]),
    Sixteen(&'static [[Lanes; 2]; 16]),
    Dct(usize),
}

impl Pass {
    pub(super) const fn of(dim: InverseTransform2dDim, len: usize) -> Self {
        use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
        let InverseTransform2dDim::Kernel(kind) = dim else {
            return Self::Identity(identity_scale(len) as i16);
        };
        match (len, kind) {
            (4, Dct) => Self::Four(&DCT4),
            (4, Adst) => Self::Four(&ADST4),
            (4, _) => Self::Four(&FDST4),
            (8, Adst) => Self::Eight(&ADST8),
            (8, Fdst) => Self::Eight(&FDST8),
            (8, Ddtx) => Self::Eight(&DDTX8),
            (8, Fddt) => Self::Eight(&FDDT8),
            (16, Adst) => Self::Sixteen(&ADST16),
            (16, Fdst) => Self::Sixteen(&FDST16),
            (16, Ddtx) => Self::Sixteen(&DDTX16),
            (16, Fddt) => Self::Sixteen(&FDDT16),
            _ => Self::Dct(len),
        }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn lanes(t: Neon, lanes: &Lanes) -> int16x8_t {
    i16x8::load_array_ref(t, &lanes.0).into()
}

#[inline]
#[target_feature(enable = "neon")]
fn reverse(v: int32x4_t) -> int32x4_t {
    let pairs = vrev64q_s32(v);
    vextq_s32::<2>(pairs, pairs)
}

#[inline]
#[target_feature(enable = "neon")]
fn narrow(lo: int32x4_t, hi: int32x4_t, shift: int32x4_t) -> int16x8_t {
    vqmovn_high_s32(vqmovn_s32(vrshlq_s32(lo, shift)), vrshlq_s32(hi, shift))
}

#[inline]
#[target_feature(enable = "neon")]
fn unsaturated(rows: &[int16x8_t]) -> bool {
    let largest = rows
        .iter()
        .fold(vdupq_n_s16(0), |m, &y| vmaxq_s16(m, vqabsq_s16(y)));
    vmaxvq_s16(largest) < i16::MAX
}

pub(super) trait Add: FnMut(usize, Option<usize>, int16x8_t) {}

impl<F: FnMut(usize, Option<usize>, int16x8_t)> Add for F {}

type Half = [[i32; 4]; 128];

#[inline]
#[target_feature(enable = "neon")]
fn get16(t: Neon, buf: &Half, at: usize) -> int16x8_t {
    vreinterpretq_s16_s32(i32x4::from_slice(t, &buf[(at / 8) & 127]).into())
}

#[inline]
#[target_feature(enable = "neon")]
fn put16(t: Neon, buf: &mut Half, at: usize, v: int16x8_t) {
    i32x4::<Neon>::simd_from(t, vreinterpretq_s32_s16(v)).store_array(&mut buf[(at / 8) & 127]);
}

static TAIL: [[[u8; 16]; 2]; 8] = {
    let mut out = [[[0xFF; 16]; 2]; 8];
    let mut n = 0;
    while n < 8 {
        let mut byte = 0;
        while byte < 4 * n {
            out[n][byte / 16][byte % 16] = (byte + 4 * (8 - n)) as u8;
            byte += 1;
        }
        n += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "neon")]
fn split8(t: Neon, v: &[i32; 8]) -> (int32x4_t, int32x4_t) {
    let (a, b) = v.split_at(4);
    (
        i32x4::from_slice(t, a).into(),
        i32x4::from_slice(t, b).into(),
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn load_tail(t: Neon, coeffs: &[i32], start: usize) -> (int32x4_t, int32x4_t) {
    let n = coeffs.len().saturating_sub(start).min(7);
    let last = coeffs
        .len()
        .checked_sub(8)
        .and_then(|at| coeffs.get(at..)?.first_chunk::<8>());
    let Some(last) = last else {
        let lanes: [i32; 8] = core::array::from_fn(|i| coeffs.get(start + i).copied().unwrap_or(0));
        return split8(t, &lanes);
    };
    let (a, b) = split8(t, last);
    let table = uint8x16x2_t(vreinterpretq_u8_s32(a), vreinterpretq_u8_s32(b));
    let [lo, hi] = TAIL[n].map(|index| vqtbl2q_u8(table, u8x16::from_slice(t, &index).into()));
    (vreinterpretq_s32_u8(lo), vreinterpretq_s32_u8(hi))
}

#[inline]
#[target_feature(enable = "neon")]
fn dequantize<const DENOM: bool>(v: int32x4_t, q2_8: uint32x4_t, denom: int32x4_t) -> int32x4_t {
    let sign = vshrq_n_s32::<31>(v);
    let product = vmulq_u32(vreinterpretq_u32_s32(vabsq_s32(v)), q2_8);
    let scaled = vrshrq_n_u32::<11>(product);
    let scaled = if DENOM {
        vshlq_u32(scaled, denom)
    } else {
        scaled
    };
    vsubq_s32(veorq_s32(vreinterpretq_s32_u32(scaled), sign), sign)
}

macro_rules! load_chunks {
    ($t:ident, $coeffs:expr, $mode:expr, $sink:expr, |$a:ident, $b:ident, $dc:ident| $f:expr) => {{
        let (coeffs, first): (&[i32], bool) = ($coeffs, $mode);
        let full = coeffs.as_chunks::<8>().0;
        for (i, lanes) in full.iter().enumerate() {
            let (($a, $b), $dc) = (split8($t, lanes), first && i == 0);
            $sink(i, $f);
        }
        if coeffs.len() % 8 == 0 {
            full.len()
        } else {
            let i = full.len();
            let (($a, $b), $dc) = (load_tail($t, coeffs, 8 * i), first && i == 0);
            $sink(i, $f);
            i + 1
        }
    }};
}

/// Returns the chunk count and the lane maxima of `|input|`, which reach `i16::MAX` where an input saturated.
#[inline]
#[target_feature(enable = "neon")]
fn load_prefix(
    t: Neon,
    coeffs: &[i32],
    (dequant, rescale): (Option<FlatDequant>, bool),
    first: bool,
    mut sink: impl FnMut(usize, int16x8_t),
) -> (usize, int16x8_t) {
    let narrow = |a, b| vqmovn_high_s32(vqmovn_s32(a), b);
    let mut largest = vdupq_n_s16(0);
    let mut fit = |v: int16x8_t| {
        largest = vmaxq_s16(largest, vqabsq_s16(v));
        v
    };
    let rescaled = |v| vqrdmulhq_n_s16(v, 2896 * 8);
    let Some(dq) = dequant else {
        let chunks = if rescale {
            load_chunks!(t, coeffs, first, sink, |a, b, _dc| rescaled(fit(narrow(
                a, b
            ))))
        } else {
            load_chunks!(t, coeffs, first, sink, |a, b, _dc| fit(narrow(a, b)))
        };
        return (chunks, largest);
    };
    let ac = vdupq_n_u32(dq.ac << 8);
    let dc = vsetq_lane_u32::<0>(dq.dc << 8, ac);
    let denom = vdupq_n_s32(-(dq.denom_shift as i32));
    macro_rules! dequant {
        ($denom:literal, $a:ident, $b:ident, $first:ident) => {{
            let a = dequantize::<$denom>($a, if $first { dc } else { ac }, denom);
            fit(narrow(a, dequantize::<$denom>($b, ac, denom)))
        }};
    }
    let chunks = match (rescale, dq.denom_shift != 0) {
        (true, true) => load_chunks!(t, coeffs, first, sink, |a, b, dc| {
            rescaled(dequant!(true, a, b, dc))
        }),
        (true, false) => load_chunks!(t, coeffs, first, sink, |a, b, dc| {
            rescaled(dequant!(false, a, b, dc))
        }),
        (false, true) => load_chunks!(t, coeffs, first, sink, |a, b, dc| dequant!(true, a, b, dc)),
        (false, false) => {
            load_chunks!(t, coeffs, first, sink, |a, b, dc| dequant!(false, a, b, dc))
        }
    };
    (chunks, largest)
}

macro_rules! load_rows {
    ($t:ident, $input:expr, $load:expr, $geometry:expr, $out:expr) => {{
        let ((coeffs, in_w), load, (coded, w), out): (
            (&[i32], usize),
            _,
            (usize, usize),
            &mut Half,
        ) = ($input, $load, $geometry, $out);
        if in_w == w {
            let (chunks, largest) =
                load_prefix($t, coeffs, load, true, |i, v| put16($t, out, 8 * i, v));
            for i in chunks..(coded * w).div_ceil(8) {
                put16($t, out, 8 * i, vdupq_n_s16(0));
            }
            largest
        } else {
            let mut largest = vdupq_n_s16(0);
            for r in 0..coded {
                let row = coeffs.get(r * in_w..).unwrap_or_default();
                let row = row.get(..in_w).unwrap_or(row);
                let (chunks, row_largest) = load_prefix($t, row, load, r == 0, |i, v| {
                    put16($t, out, r * w + 8 * i, v);
                });
                largest = vmaxq_s16(largest, row_largest);
                for i in chunks..w / 8 {
                    put16($t, out, r * w + 8 * i, vdupq_n_s16(0));
                }
            }
            largest
        }
    }};
}

#[inline]
#[target_feature(enable = "neon")]
fn scale(v: int16x8_t, scale: i16, shift: int32x4_t) -> int16x8_t {
    narrow(
        vmull_n_s16(vget_low_s16(v), scale),
        vmull_high_n_s16(v, scale),
        shift,
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn add8(dst: &mut [u8], at: usize, v: int16x8_t) {
    if let Some(out) = dst.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<8>) {
        *out = add_bytes(u64::from_le_bytes(*out), v).to_le_bytes();
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn add4x2(dst: &mut [u8], at: usize, stride: usize, v: int16x8_t) {
    let word = |dst: &[u8], at: usize| {
        dst.get(at..)
            .and_then(<[u8]>::first_chunk::<4>)
            .map_or(0, |b| u32::from_le_bytes(*b))
    };
    let pred = u64::from(word(dst, at)) | u64::from(word(dst, at + stride)) << 32;
    let sum = add_bytes(pred, v);
    for (at, half) in [(at, sum as u32), (at + stride, (sum >> 32) as u32)] {
        if let Some(out) = dst.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<4>) {
            *out = half.to_le_bytes();
        }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn add_bytes(pred: u64, v: int16x8_t) -> u64 {
    let pred = vreinterpretq_s16_u16(vmovl_u8(vcreate_u8(pred)));
    vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovun_s16(vqaddq_s16(v, pred))))
}

#[inline]
#[target_feature(enable = "neon")]
fn bytes(dst: &mut [u8]) -> impl Add + '_ {
    |at, pair, v| match pair {
        None => add8(dst, at, v),
        Some(stride) => add4x2(dst, at, stride, v),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn add16_u8(t: Neon, dst: &mut [u8], at: usize, lo: int16x8_t, hi: int16x8_t) {
    let Some(out) = dst.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<16>) else {
        return;
    };
    let pred: uint8x16_t = u8x16::from_slice(t, out).into();
    let p_lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(pred)));
    let p_hi = vreinterpretq_s16_u16(vmovl_high_u8(pred));
    let sum = vcombine_u8(
        vqmovun_s16(vqaddq_s16(lo, p_lo)),
        vqmovun_s16(vqaddq_s16(hi, p_hi)),
    );
    u8x16::<Neon>::simd_from(t, sum).store_array(out);
}

#[inline]
#[target_feature(enable = "neon")]
fn clip_words(t: Neon, out: &mut [u16; 8], v: int16x8_t, max: uint16x8_t) {
    let sum = vminq_u16(vsqaddq_u16(u16x8::load_array_ref(t, out).into(), v), max);
    u16x8::<Neon>::simd_from(t, sum).store_array(out);
}

#[inline]
#[target_feature(enable = "neon")]
fn add8_words(t: Neon, dst: &mut [u16], at: usize, v: int16x8_t, max: uint16x8_t) {
    if let Some(out) = dst.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<8>) {
        clip_words(t, out, v, max);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn add4x2_words(t: Neon, dst: &mut [u16], at: usize, stride: usize, v: int16x8_t, max: uint16x8_t) {
    let read4 = |off| {
        dst.get(off..)
            .and_then(<[u16]>::first_chunk::<4>)
            .copied()
            .unwrap_or([0; 4])
    };
    let ([a0, a1, a2, a3], [b0, b1, b2, b3]) = (read4(at), read4(at + stride));
    let pred: uint16x8_t = u16x8::load_array(t, [a0, a1, a2, a3, b0, b1, b2, b3]).into();
    let sum = u16x8::<Neon>::simd_from(t, vminq_u16(vsqaddq_u16(pred, v), max)).to_array();
    for (off, vals) in [
        (at, [sum[0], sum[1], sum[2], sum[3]]),
        (at + stride, [sum[4], sum[5], sum[6], sum[7]]),
    ] {
        if let Some(out) = dst.get_mut(off..).and_then(<[u16]>::first_chunk_mut::<4>) {
            *out = vals;
        }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn words(t: Neon, dst: &mut [u16], max: uint16x8_t) -> impl Add + '_ {
    move |at, pair, v| match pair {
        None => add8_words(t, dst, at, v, max),
        Some(stride) => add4x2_words(t, dst, at, stride, v, max),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn tile_sink<'a>(t: Neon, tile: &'a mut Half) -> impl Add + 'a {
    move |at, _pair, v| put16(t, tile, at, v)
}

#[inline]
#[target_feature(enable = "neon")]
fn add_constant(t: Neon, dst: &mut [u8], (w, h, stride): (usize, usize, usize), residual: i32) {
    let (up, down) = (
        vdupq_n_u8(residual.clamp(0, 255) as u8),
        vdupq_n_u8((-residual).clamp(0, 255) as u8),
    );
    let apply = |v: uint8x16_t| vqsubq_u8(vqaddq_u8(v, up), down);
    let apply8 = |bytes: u64| {
        let sum = apply(vcombine_u8(vcreate_u8(bytes), vcreate_u8(0)));
        vgetq_lane_u64::<0>(vreinterpretq_u64_u8(sum))
    };
    for rest in dst.chunks_mut(stride.max(1)).take(h) {
        if w == 4 {
            if let Some(out) = rest.first_chunk_mut::<4>() {
                *out = (apply8(u64::from(u32::from_le_bytes(*out))) as u32).to_le_bytes();
            }
        } else if w == 8 {
            if let Some(out) = rest.first_chunk_mut::<8>() {
                *out = apply8(u64::from_le_bytes(*out)).to_le_bytes();
            }
        } else {
            for out in rest.as_chunks_mut::<16>().0.iter_mut().take(w / 16) {
                let sum = apply(u8x16::from_slice(t, out).into());
                u8x16::<Neon>::simd_from(t, sum).store_array(out);
            }
        }
    }
}

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_flat(
        t: Neon,
        shape: InverseTransformAdd,
        coefficient: (i32, Option<FlatDequant>),
        target: (&mut [u8], usize),
    ) {
        let ((dc, dequant), (dst, stride)) = (coefficient, target);
        let x = vdupq_n_s32(dc);
        let x = match dequant {
            Some(dq) => {
                let denom = vdupq_n_s32(-(dq.denom_shift as i32));
                dequantize::<true>(x, vdupq_n_u32(dq.dc << 8), denom)
            }
            None => x,
        };
        let x = vqmovn_s32(x);
        let x = if shape.rescale {
            vqrdmulh_n_s16(x, 2896 * 8)
        } else {
            x
        };
        let shift = |s: u8| vdupq_n_s32(-i32::from(s));
        let row = vqmovn_s32(vrshlq_s32(vmull_n_s16(x, 64), shift(shape.row_shift)));
        let col = vqmovn_s32(vrshlq_s32(vmull_n_s16(row, 64), shift(shape.col_shift)));
        let r = i32::from(vget_lane_s16::<0>(col)).clamp(-256, 255);
        add_constant(t, dst, (shape.w(), shape.h(), stride), r);
    }
);

#[inline(never)]
#[target_feature(enable = "neon")]
fn transform<const WORDS: bool, D, A: Add>(
    t: Neon,
    shape: InverseTransformAdd,
    (coeffs, in_w, dequant): (&[i32], usize, Option<FlatDequant>),
    (dst, stride): (D, usize),
    adder: impl FnOnce(D) -> A,
    scratch: &mut [i32; 32 * 32],
) -> Result<(), usize> {
    let mut add = adder(dst);
    let (w, h) = (shape.adj_w(), shape.adj_h());
    let Some((inputs, rest)) = scratch
        .as_chunks_mut::<4>()
        .0
        .split_first_chunk_mut::<128>()
    else {
        return Err(0);
    };
    let Some(rows) = rest.first_chunk_mut::<128>() else {
        return Err(0);
    };
    let row_shift = vdupq_n_s32(-i32::from(shape.row_shift));
    let col_shift = vdupq_n_s32(-i32::from(shape.col_shift));
    let (row, col) = shape.passes;
    let mut packed = |at: usize, v: int16x8_t| {
        if w == 4 {
            add(at / 4 * stride, Some(stride), v);
        } else {
            add(at / w * stride + at % w, None, v);
        }
    };
    if (w, h, in_w) == (8, 8, 8) {
        let shifts = (row_shift, col_shift);
        return block8::<WORDS>(
            t,
            (row, col),
            (coeffs, (dequant, shape.rescale)),
            shifts,
            (|at, v| add(at, None, v), stride),
        )
        .then_some(())
        .ok_or(0);
    }
    let coded = coeffs.len().div_ceil(in_w).min(h);
    let coded = if w == 4 {
        coded.next_multiple_of(2)
    } else {
        coded
    };
    let largest = load_rows!(
        t,
        (coeffs, in_w),
        (dequant, shape.rescale),
        (coded, w),
        inputs
    );
    if WORDS && !unsaturated(&[largest]) {
        return Err(0);
    }
    if let (Pass::Identity(row_scale), Pass::Identity(col_scale)) = (row, col) {
        let (largest, shift) = (i32::from(vmaxvq_s16(largest)), shape.row_shift);
        if WORDS
            && (largest * i32::from(row_scale) + (1 << (shift - 1))) >> shift > i32::from(i16::MAX)
        {
            return Err(0);
        }
        for at in (0..coded * w).step_by(8) {
            let y = scale(get16(t, inputs, at), row_scale, row_shift);
            packed(at, scale(y, col_scale, col_shift));
        }
        return Ok(());
    }
    let geometry = (coded, w);
    if let (false, Pass::Identity(col_scale)) = (WORDS, col) {
        row_pass(t, row, geometry, inputs, |r, k, [lo, hi]| {
            let y = narrow(lo, hi, row_shift);
            packed(r * w + 8 * k, scale(y, col_scale, col_shift));
        });
        return Ok(());
    }
    let mut largest = largest;
    row_pass(t, row, geometry, inputs, |r, k, [lo, hi]| {
        let y = narrow(lo, hi, row_shift);
        put16(t, rows, r * w + 8 * k, y);
        if WORDS {
            largest = vmaxq_s16(largest, vqabsq_s16(y));
        }
    });
    if WORDS && !unsaturated(&[largest]) {
        return Err(coded);
    }
    for r in coded..coded.next_multiple_of(4).min(h) {
        for k in 0..w / 8 {
            put16(t, rows, r * w + 8 * k, vdupq_n_s16(0));
        }
    }
    let cols = &mut Columns {
        rows,
        w,
        coded: coded.next_multiple_of(2).min(h),
        shift: col_shift,
        add,
        stride,
    };
    col_pass(t, col, cols);
    Ok(())
}

#[inline]
#[target_feature(enable = "neon")]
fn small<const WORDS: bool>(
    t: Neon,
    shape: InverseTransformAdd,
    (coeffs, dequant): (&[i32], Option<FlatDequant>),
    mut add: impl Add,
    stride: usize,
) -> bool {
    let w = shape.w();
    let passes = shape.passes;
    let shift = |s: u8| vdupq_n_s32(-i32::from(s));
    let shifts = (shift(shape.row_shift), shift(shape.col_shift));
    let mut x = [vdupq_n_s16(0); 4];
    let (_, largest) = load_prefix(t, coeffs, (dequant, shape.rescale), true, |i, v| {
        x[i % 4] = v;
    });
    if WORDS && !unsaturated(&[largest]) {
        return false;
    }
    if shape.h() == 4 && w == 4 {
        let Some([top, bottom]) = block4x4::<WORDS>(t, passes, [x[0], x[1]], shifts) else {
            return false;
        };
        add(0, Some(stride), top);
        add(2 * stride, Some(stride), bottom);
    } else if w == 8 {
        let Some(y) = block8x4::<WORDS>(t, passes, x, shifts) else {
            return false;
        };
        for (r, y) in y.into_iter().enumerate() {
            add(r * stride, None, y);
        }
    } else {
        let Some(y) = block4x8::<WORDS>(t, passes, x, shifts) else {
            return false;
        };
        for (p, y) in y.into_iter().enumerate() {
            add(2 * p * stride, Some(stride), y);
        }
    }
    true
}

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], usize, Option<FlatDequant>),
        target: (&mut [u8], usize),
        scratch: &mut [i32; 32 * 32],
    ) {
        let _ = transform::<false, _, _>(t, shape, input, target, |dst| bytes(dst), scratch);
    }
);

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_small(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], Option<FlatDequant>),
        target: (&mut [u8], usize),
    ) {
        let (dst, stride) = target;
        small::<false>(t, shape, input, bytes(dst), stride);
    }
);

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_words(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], usize, Option<FlatDequant>),
        target: (&mut [u16], usize, BitDepth),
        scratch: &mut [i32; 32 * 32],
    ) -> Result<(), usize> {
        let ((coeffs, in_w, dequant), (dst, stride, bit_depth)) = (input, target);
        let (w, h) = (shape.w(), shape.h());
        let max = vdupq_n_u16(bit_depth.max_sample());
        if in_w == w && w * h <= 32 {
            let add = words(t, dst, max);
            return small::<true>(t, shape, (coeffs, dequant), add, stride)
                .then_some(())
                .ok_or(0);
        }
        let target = (dst, stride);
        transform::<true, _, _>(t, shape, input, target, |dst| words(t, dst, max), scratch)
    }
);

macro_rules! scaled_add {
    ($t:ident, $shape:expr, $coeffs_len:expr, $tile:expr, $stride:expr, $put4:expr, $put8:expr, $put16:expr) => {{
        let (adj_w, adj_h) = ($shape.adj_w(), $shape.adj_h());
        let (sx, sy) = ($shape.w() / adj_w, $shape.h() / adj_h);
        let rows_out = if matches!($shape.passes.1, Pass::Identity(_)) {
            $coeffs_len.div_ceil(adj_w).min(adj_h)
        } else {
            adj_h
        };
        if adj_w == 4 {
            for r in (0..rows_out).step_by(2) {
                let (v, base) = (get16($t, $tile, r * 4), r * sy * $stride);
                $put4(base, vcombine_s16(vget_low_s16(v), vget_low_s16(v)));
                $put4(
                    base + 2 * $stride,
                    vcombine_s16(vget_high_s16(v), vget_high_s16(v)),
                );
            }
        } else {
            for r in 0..rows_out {
                let base = r * sy * $stride;
                for k in 0..adj_w / 8 {
                    let v = get16($t, $tile, r * adj_w + 8 * k);
                    if sx == 2 {
                        let (lo, hi) = (vzip1q_s16(v, v), vzip2q_s16(v, v));
                        $put16(base + 16 * k, lo, hi);
                        if sy == 2 {
                            $put16(base + $stride + 16 * k, lo, hi);
                        }
                    } else {
                        $put8(base + 8 * k, v);
                        if sy == 2 {
                            $put8(base + $stride + 8 * k, v);
                        }
                    }
                }
            }
        }
    }};
}

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_scaled(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], Option<FlatDequant>),
        target: (&mut [u8], usize),
        scratch: &mut InverseTransformAddScratch,
    ) {
        let (adj_w, (coeffs, dequant), [s0, s1], (dst, stride)) =
            (shape.adj_w(), input, scratch, target);
        let Some(tile) = s1.as_chunks_mut::<4>().0.first_chunk_mut::<128>() else {
            return;
        };
        let _ = transform::<false, _, _>(
            t,
            shape,
            (coeffs, adj_w, dequant),
            (&mut *tile, adj_w),
            |tile| tile_sink(t, tile),
            s0,
        );
        scaled_add!(
            t,
            shape,
            coeffs.len(),
            tile,
            stride,
            |at, v| add4x2(dst, at, stride, v),
            |at, v| add8(dst, at, v),
            |at, lo, hi| add16_u8(t, dst, at, lo, hi)
        );
    }
);

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_scaled_words(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], Option<FlatDequant>),
        target: (&mut [u16], usize, BitDepth),
        scratch: &mut InverseTransformAddScratch,
    ) -> Result<(), usize> {
        let (adj_w, (coeffs, dequant), [s0, s1], (dst, stride, bd)) =
            (shape.adj_w(), input, scratch, target);
        let Some(tile) = s0.as_chunks_mut::<4>().0.first_chunk_mut::<128>() else {
            return Err(0);
        };
        transform::<true, _, _>(
            t,
            shape,
            (coeffs, adj_w, dequant),
            (&mut *tile, adj_w),
            |tile| tile_sink(t, tile),
            s1,
        )?;
        let max = vdupq_n_u16(bd.max_sample());
        scaled_add!(
            t,
            shape,
            coeffs.len(),
            tile,
            stride,
            |at, v| add4x2_words(t, dst, at, stride, v, max),
            |at, v| add8_words(t, dst, at, v, max),
            |at, lo, hi| {
                add8_words(t, dst, at, lo, max);
                add8_words(t, dst, at + 8, hi, max);
            }
        );
        Ok(())
    }
);

#[inline]
#[target_feature(enable = "neon")]
fn residuals(t: Neon, out: &mut [i32], bound: i32) -> impl Add + '_ {
    let lo = vdupq_n_s16(-bound as i16);
    let hi = vdupq_n_s16((bound - 1) as i16);
    move |at, _pair, v| {
        let v = vmaxq_s16(vminq_s16(v, hi), lo);
        if let Some([a, b]) = out
            .get_mut(at..)
            .and_then(|s| s.as_chunks_mut::<4>().0.first_chunk_mut::<2>())
        {
            i32x4::<Neon>::simd_from(t, vmovl_s16(vget_low_s16(v))).store_array(a);
            i32x4::<Neon>::simd_from(t, vmovl_high_s16(v)).store_array(b);
        }
    }
}

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn add_residual(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], Option<FlatDequant>, BitDepth),
        residual: &mut [i32],
        scratch: &mut [i32; 32 * 32],
    ) -> bool {
        let ((coeffs, dequant, bit_depth), (w, h)) = (input, (shape.w(), shape.h()));
        if coeffs.is_empty() {
            residual.fill(0);
            return true;
        }
        let bound = bounds(bit_depth).1;
        let words = bit_depth != BitDepth::Eight;
        macro_rules! run_res {
            ($w:expr) => {
                if w * h <= 32 {
                    small::<$w>(
                        t,
                        shape,
                        (coeffs, dequant),
                        residuals(t, &mut *residual, bound),
                        w,
                    )
                } else {
                    transform::<$w, _, _>(
                        t,
                        shape,
                        (coeffs, w, dequant),
                        (&mut *residual, w),
                        |dst| residuals(t, dst, bound),
                        scratch,
                    )
                    .is_ok()
                }
            };
        }
        let ok = if words {
            run_res!(true)
        } else {
            run_res!(false)
        };
        if ok && matches!(shape.passes.1, Pass::Identity(_)) {
            let written = (coeffs.len().div_ceil(w).min(h) * w).min(residual.len());
            residual[written..].fill(0);
        }
        ok
    }
);

fearless_simd::kernel!(
    #[cold]
    #[inline(never)]
    pub(super) fn wide_rows(
        t: Neon,
        shape: InverseTransformAdd,
        coded: usize,
        scratch: &mut InverseTransformAddScratch,
        bit_depth: BitDepth,
    ) {
        let [out, scratch] = scratch;
        let Some(inputs) = scratch.as_chunks::<4>().0.first_chunk::<128>() else {
            return;
        };
        let (w, shift) = (shape.adj_w(), vdupq_n_s32(-i32::from(shape.row_shift)));
        let bound = bounds(bit_depth).0;
        let (low, high) = (vdupq_n_s32(-bound), vdupq_n_s32(bound - 1));
        let out = out.as_chunks_mut::<4>().0;
        row_pass(t, shape.passes.0, (coded, w), inputs, |r, k, sums| {
            for (i, v) in sums.into_iter().enumerate() {
                if let Some(out) = out.get_mut((r * w + 8 * k) / 4 + i) {
                    let v = vmaxq_s32(vminq_s32(vrshlq_s32(v, shift), high), low);
                    i32x4::<Neon>::simd_from(t, v).store_array(out);
                }
            }
        });
    }
);
