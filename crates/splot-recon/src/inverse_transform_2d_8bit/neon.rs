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
        let (coeffs, (first, skip)): (&[i32], (bool, bool)) = ($coeffs, $mode);
        let full = coeffs.as_chunks::<8>().0;
        let quiet = |(a, b): (int32x4_t, int32x4_t)| {
            skip && vmaxvq_u32(vreinterpretq_u32_s32(vorrq_s32(a, b))) == 0
        };
        for (i, lanes) in full.iter().enumerate() {
            let (($a, $b), $dc) = (split8($t, lanes), first && i == 0);
            if !quiet(($a, $b)) {
                $sink(i, $f);
            }
        }
        if coeffs.len() % 8 == 0 {
            full.len()
        } else {
            let i = full.len();
            let (($a, $b), $dc) = (load_tail($t, coeffs, 8 * i), first && i == 0);
            if !quiet(($a, $b)) {
                $sink(i, $f);
            }
            i + 1
        }
    }};
}

#[inline]
#[target_feature(enable = "neon")]
fn load_prefix<const SKIP: bool>(
    t: Neon,
    coeffs: &[i32],
    (dequant, rescale): (Option<FlatDequant>, bool),
    first: bool,
    mut sink: impl FnMut(usize, int16x8_t),
) -> usize {
    let first = (first, SKIP);
    let narrow = |a, b| vqmovn_high_s32(vqmovn_s32(a), b);
    let Some(dq) = dequant else {
        return if rescale {
            load_chunks!(t, coeffs, first, sink, |a, b, _dc| {
                vqrdmulhq_n_s16(narrow(a, b), 2896 * 8)
            })
        } else {
            load_chunks!(t, coeffs, first, sink, |a, b, _dc| narrow(a, b))
        };
    };
    let ac = vdupq_n_u32(dq.ac << 8);
    let dc = vsetq_lane_u32::<0>(dq.dc << 8, ac);
    let denom = vdupq_n_s32(-(dq.denom_shift as i32));
    macro_rules! dequant {
        ($denom:literal, $a:ident, $b:ident, $first:ident) => {{
            let a = dequantize::<$denom>($a, if $first { dc } else { ac }, denom);
            narrow(a, dequantize::<$denom>($b, ac, denom))
        }};
    }
    match (rescale, dq.denom_shift != 0) {
        (true, true) => load_chunks!(t, coeffs, first, sink, |a, b, dc| {
            vqrdmulhq_n_s16(dequant!(true, a, b, dc), 2896 * 8)
        }),
        (true, false) => load_chunks!(t, coeffs, first, sink, |a, b, dc| {
            vqrdmulhq_n_s16(dequant!(false, a, b, dc), 2896 * 8)
        }),
        (false, true) => load_chunks!(t, coeffs, first, sink, |a, b, dc| dequant!(true, a, b, dc)),
        (false, false) => {
            load_chunks!(t, coeffs, first, sink, |a, b, dc| dequant!(false, a, b, dc))
        }
    }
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
            let chunks =
                load_prefix::<false>($t, coeffs, load, true, |i, v| put16($t, out, 8 * i, v));
            for i in chunks..(coded * w).div_ceil(8) {
                put16($t, out, 8 * i, vdupq_n_s16(0));
            }
        } else {
            for r in 0..coded {
                let row = coeffs.get(r * in_w..).unwrap_or_default();
                let row = row.get(..in_w).unwrap_or(row);
                let chunks = load_prefix::<false>($t, row, load, r == 0, |i, v| {
                    put16($t, out, r * w + 8 * i, v);
                });
                for i in chunks..w / 8 {
                    put16($t, out, r * w + 8 * i, vdupq_n_s16(0));
                }
            }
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
fn clip_words(t: Neon, out: &mut [u16; 8], v: int16x8_t, max: uint16x8_t) {
    let sum = vminq_u16(vsqaddq_u16(u16x8::load_array_ref(t, out).into(), v), max);
    u16x8::<Neon>::simd_from(t, sum).store_array(out);
}

#[inline]
#[target_feature(enable = "neon")]
fn words(t: Neon, dst: &mut [u16], max: uint16x8_t) -> impl Add + '_ {
    move |at, pair, v| {
        let Some(stride) = pair else {
            if let Some(out) = dst.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<8>) {
                clip_words(t, out, v, max);
            }
            return;
        };
        let [a0, a1, a2, a3] = dst
            .get(at..)
            .and_then(<[u16]>::first_chunk::<4>)
            .copied()
            .unwrap_or([0; 4]);
        let [b0, b1, b2, b3] = dst
            .get(at + stride..)
            .and_then(<[u16]>::first_chunk::<4>)
            .copied()
            .unwrap_or([0; 4]);
        let pred: uint16x8_t = u16x8::load_array(t, [a0, a1, a2, a3, b0, b1, b2, b3]).into();
        let sum = u16x8::<Neon>::simd_from(t, vminq_u16(vsqaddq_u16(pred, v), max)).to_array();
        if let Some(out) = dst.get_mut(at..).and_then(<[u16]>::first_chunk_mut::<4>) {
            *out = [sum[0], sum[1], sum[2], sum[3]];
        }
        if let Some(out) = dst
            .get_mut(at + stride..)
            .and_then(<[u16]>::first_chunk_mut::<4>)
        {
            *out = [sum[4], sum[5], sum[6], sum[7]];
        }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn inputs_fit(t: Neon, coeffs: &[i32], dequant: Option<FlatDequant>) -> bool {
    let (chunks, rest) = coeffs.as_chunks::<8>();
    let magnitude = |(a, b): (int32x4_t, int32x4_t)| {
        vmaxq_u32(
            vreinterpretq_u32_s32(vabsq_s32(a)),
            vreinterpretq_u32_s32(vabsq_s32(b)),
        )
    };
    let mut largest = if rest.is_empty() {
        vdupq_n_u32(0)
    } else {
        magnitude(load_tail(t, coeffs, 8 * chunks.len()))
    };
    for chunk in chunks {
        largest = vmaxq_u32(largest, magnitude(split8(t, chunk)));
    }
    let largest = u64::from(vmaxvq_u32(largest));
    let level = match dequant {
        Some(dq) => {
            let dc = coeffs.first().map_or(0, |c| u64::from(c.unsigned_abs()));
            let product = (largest * u64::from(dq.ac)).max(dc * u64::from(dq.dc));
            (product + 4) >> (3 + dq.denom_shift)
        }
        None => largest,
    };
    i16::try_from(level).is_ok()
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
    let (w, h) = (shape.w(), shape.h());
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
    if let (false, Pass::Identity(row_scale), Pass::Identity(col_scale), true) =
        (WORDS, row, col, in_w == w)
    {
        let load = (dequant, shape.rescale);
        load_prefix::<true>(t, coeffs, load, true, |i, v| {
            packed(
                8 * i,
                scale(scale(v, row_scale, row_shift), col_scale, col_shift),
            );
        });
        return Ok(());
    }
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
    load_rows!(
        t,
        (coeffs, in_w),
        (dequant, shape.rescale),
        (coded, w),
        inputs
    );
    let geometry = (coded, w);
    if let (false, Pass::Identity(col_scale)) = (WORDS, col) {
        row_pass(t, row, geometry, inputs, |r, k, [lo, hi]| {
            let y = narrow(lo, hi, row_shift);
            packed(r * w + 8 * k, scale(y, col_scale, col_shift));
            true
        });
        return Ok(());
    }
    let whole = row_pass(t, row, geometry, inputs, |r, k, [lo, hi]| {
        let y = narrow(lo, hi, row_shift);
        put16(t, rows, r * w + 8 * k, y);
        !WORDS || unsaturated(&[y])
    });
    if !whole {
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
    load_prefix::<false>(t, coeffs, (dequant, shape.rescale), true, |i, v| {
        x[i % 4] = v;
    });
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
    pub(super) fn add_flat_words(
        t: Neon,
        shape: InverseTransformAdd,
        residual: i32,
        target: (&mut [u16], usize, BitDepth),
    ) {
        let (dst, stride, bit_depth) = target;
        let (w, h) = (shape.w(), shape.h());
        let (v, max) = (
            vdupq_n_s16(residual as i16),
            vdupq_n_u16(bit_depth.max_sample()),
        );
        if w == 4 {
            let mut add = words(t, dst, max);
            for r in (0..h).step_by(2) {
                add(r * stride, Some(stride), v);
            }
            return;
        }
        for row in dst.chunks_mut(stride.max(1)).take(h) {
            for out in row.get_mut(..w).unwrap_or_default().as_chunks_mut::<8>().0 {
                clip_words(t, out, v, max);
            }
        }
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
        if !inputs_fit(t, coeffs, dequant) {
            return Err(0);
        }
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

#[inline]
#[target_feature(enable = "neon")]
fn residuals(t: Neon, dst: &mut [i32], min: int16x8_t, max: int16x8_t) -> impl Add + '_ {
    move |at, pair, v| {
        let clamped = vmaxq_s16(vminq_s16(v, max), min);
        let lo = i32x4::simd_from(t, vmovl_s16(vget_low_s16(clamped)));
        let hi = i32x4::simd_from(t, vmovl_high_s16(clamped));
        if let Some(stride) = pair {
            if let Some(out) = dst.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<4>) {
                lo.store_array(out);
            }
            if let Some(out) = dst
                .get_mut(at + stride..)
                .and_then(<[i32]>::first_chunk_mut::<4>)
            {
                hi.store_array(out);
            }
            return;
        }
        if let Some(out) = dst.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<8>) {
            let (a, b) = out.split_at_mut(4);
            if let (Some(a), Some(b)) = (a.first_chunk_mut::<4>(), b.first_chunk_mut::<4>()) {
                lo.store_array(a);
                hi.store_array(b);
            }
        }
    }
}

fearless_simd::kernel!(
    #[inline(never)]
    pub(super) fn residual(
        t: Neon,
        shape: InverseTransformAdd,
        input: (&[i32], Option<FlatDequant>),
        dst: &mut [i32],
        bit_depth: BitDepth,
        scratch: &mut [i32; 32 * 32],
    ) -> bool {
        let (coeffs, dequant) = input;
        let (w, h) = (shape.w(), shape.h());
        if !inputs_fit(t, coeffs, dequant) {
            return false;
        }
        if coeffs.is_empty() {
            dst.fill(0);
            return true;
        }
        if matches!(shape.passes.1, Pass::Identity(_)) {
            dst.fill(0);
        }
        let bound = 1i16 << bit_depth.bits();
        let (min, max) = (vdupq_n_s16(-bound), vdupq_n_s16(bound - 1));
        if w * h <= 32 {
            let sink = residuals(t, dst, min, max);
            return small::<true>(t, shape, (coeffs, dequant), sink, w);
        }
        transform::<true, _, _>(
            t,
            shape,
            (coeffs, w, dequant),
            (dst, w),
            |dst| residuals(t, dst, min, max),
            scratch,
        )
        .is_ok()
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
        let (w, shift) = (shape.w(), vdupq_n_s32(-i32::from(shape.row_shift)));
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
            true
        });
    }
);
