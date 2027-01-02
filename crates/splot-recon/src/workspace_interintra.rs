// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.29 intra mode variant mask and § 7.13.3.30 interintra blend.

use super::{CurrentFramePlane, CurrentFrameWorkspace, checked_sample_block_rect};
#[cfg(target_arch = "x86_64")]
use crate::intra_smooth::publish_rows;
use crate::{IntraRectBlockSize, PlaneId, ReconSample, Result, error::ovf};
use fearless_simd::{Simd, i32x4, prelude::*, u8x16, u16x8, u32x4};
use splot_core::simd::SimdBackend;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[derive(Clone, Copy)]
enum BawpByteRows {
    Four,
    Eight,
    Wide,
}

#[derive(Clone, Copy)]
enum BawpKernel {
    Generic(SimdBackend),
    #[cfg(target_arch = "x86_64")]
    Avx2(fearless_simd::Avx2, BawpByteRows),
    #[cfg(target_arch = "aarch64")]
    Neon(fearless_simd::Neon, BawpByteRows),
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn apply_bawp_neon<T: ReconSample>(
    token: fearless_simd::Neon,
    kind: BawpByteRows,
    rows: &mut [T],
    (st, wid): (usize, usize),
    (alpha, beta, max): (i16, i32, i32),
) -> Result<()> {
    if let Some(bytes) = T::u8_slice_mut(&mut *rows) {
        bawp_u8_neon(token, bytes, st, (wid, kind), alpha, beta);
        return Ok(());
    }
    let words = T::u16_slice_mut(rows).ok_or(crate::error::bad_depth::<T>(crate::BitDepth::Ten))?;
    bawp_u16_neon(token, words, st, (wid, kind), alpha, beta, max as u16);
    Ok(())
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn apply_bawp_avx2<T: ReconSample>(
    token: fearless_simd::Avx2,
    kind: BawpByteRows,
    rows: &mut [T],
    (st, wid): (usize, usize),
    (alpha, beta, max): (i16, i32, i32),
) -> Result<()> {
    if let Some(bytes) = T::u8_slice_mut(&mut *rows) {
        bawp_u8_avx2(token, bytes, st, (wid, kind), alpha, beta);
        return Ok(());
    }
    let words = T::u16_slice_mut(rows).ok_or(crate::error::bad_depth::<T>(crate::BitDepth::Ten))?;
    bawp_u16_avx2(token, words, st, (wid, kind), alpha, beta, max);
    Ok(())
}

impl BawpKernel {
    #[inline]
    fn select<T: ReconSample>(be: SimdBackend, wid: usize, hgt: usize, max: i32) -> Self {
        #[cfg(target_arch = "x86_64")]
        if let Some(tok) = be.avx2_token() {
            let rows = match (T::MAX_VALUE == 255, wid) {
                (true, 4) if max == 255 && hgt.is_multiple_of(4) => Some(BawpByteRows::Four),
                (true, 8) if max == 255 && hgt.is_multiple_of(2) => Some(BawpByteRows::Eight),
                (true, _) if max == 255 && wid.is_multiple_of(16) => Some(BawpByteRows::Wide),
                (false, 4) if hgt.is_multiple_of(2) => Some(BawpByteRows::Four),
                (false, 8) => Some(BawpByteRows::Eight),
                (false, _) if wid.is_multiple_of(8) => Some(BawpByteRows::Wide),
                _ => None,
            };
            if let Some(rows) = rows {
                return Self::Avx2(tok, rows);
            }
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(tok) = be.neon_token() {
            let u8_mode = T::MAX_VALUE == 255;
            let ok = if u8_mode { max == 255 } else { max <= 4095 };
            let rows = match (ok, wid) {
                (true, 4) => Some(BawpByteRows::Four),
                (true, 8) => Some(BawpByteRows::Eight),
                (true, _) if wid.is_multiple_of(if u8_mode { 16 } else { 8 }) => {
                    Some(BawpByteRows::Wide)
                }
                _ => None,
            };
            if let Some(rows) = rows {
                return Self::Neon(tok, rows);
            }
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let _ = (wid, hgt, max, T::MAX_VALUE);
        #[cfg(target_arch = "aarch64")]
        let _ = hgt;
        Self::Generic(be)
    }
}

#[expect(clippy::inline_always, reason = "BAWP row loop inside SIMD scope")]
#[inline(always)]
fn apply_bawp_rows<P: Copy + Default, const N: usize>(
    rows: &mut [P],
    st: usize,
    wid: usize,
    mut step: impl FnMut(&mut [P; N], usize),
) {
    for row in rows.chunks_mut(st) {
        let (chunks, tail) = row.get_mut(..wid).unwrap_or_default().as_chunks_mut::<N>();
        for c in chunks {
            step(c, N);
        }
        if !tail.is_empty() {
            let mut p = [P::default(); N];
            p[..tail.len()].copy_from_slice(tail); // splot-copy-ok: pad BAWP row tail
            step(&mut p, tail.len());
            tail.copy_from_slice(&p[..tail.len()]); // splot-copy-ok: write BAWP row tail
        }
    }
}

#[inline]
fn apply_bawp_simd<S: Simd, T: ReconSample>(
    simd: S,
    rows: &mut [T],
    (st, wid): (usize, usize),
    (alpha, beta, max): (i16, i32, i32),
) {
    splot_core::in_scope!(simd, {
        let (alpha, clamp_max) = (i32::from(alpha), max.min(i32::from(u16::MAX)));
        let scale4 = |v: u32x4<S>| -> u32x4<S> {
            ((v.bitcast::<i32x4<S>>() * alpha + beta) >> 8)
                .max(0)
                .min(clamp_max)
                .bitcast()
        };
        let scale8 = |v: u16x8<S>| {
            let (lo, hi) = v.widen();
            simd.narrow_u32x4(scale4(lo), scale4(hi))
        };
        if let Some(rows) = T::u8_slice_mut(rows) {
            apply_bawp_rows::<u8, 16>(rows, st, wid, |c, n| {
                let (lo, hi) = u8x16::load_array_ref(simd, c).widen();
                let sc = scale8(lo);
                sc.narrow(if n <= 8 { sc } else { scale8(hi) })
                    .store_array(c);
            });
        } else if let Some(rows) = T::u16_slice_mut(rows) {
            apply_bawp_rows::<u16, 8>(rows, st, wid, |c, _| {
                scale8(u16x8::load_array_ref(simd, c)).store_array(c);
            });
        }
    });
}

const II_WEIGHTS_1D: [u8; 128] = [
    60, 58, 56, 54, 52, 50, 48, 47, 45, 44, 42, 41, 39, 38, 37, 35, 34, 33, 32, 31, 30, 29, 28, 27,
    26, 25, 24, 23, 22, 22, 21, 20, 19, 19, 18, 18, 17, 16, 16, 15, 15, 14, 14, 13, 13, 12, 12, 12,
    11, 11, 10, 10, 10, 9, 9, 9, 8, 8, 8, 8, 7, 7, 7, 7, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 4, 4, 4, 4,
    4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];
const II_SCALED_WEIGHTS: [[u8; 64]; 5] = {
    let (mut rows, mut k) = ([[0; 64]; 5], 0);
    while k < 5 {
        let mut j = 0;
        while j < 64 {
            let i = j << (k + 1);
            rows[k][j] = II_WEIGHTS_1D[if i < 127 { i } else { 127 }];
            j += 1;
        }
        k += 1;
    }
    rows
};
const MASK_MASTER_SIZE: usize = 128;
const SHARP_MASK_FIRST_ROW: usize = (MASK_MASTER_SIZE - 32) / 2;
const MAX_WEDGE_TYPES: usize = 68;
const WEDGE_ANGLES: usize = 20;
const WEDGE_COS_LUT: [i8; WEDGE_ANGLES] = [
    32, 32, 32, 16, 16, 0, -16, -16, -32, -32, -32, -32, -32, -16, -16, 0, 16, 16, 32, 32,
];
const WEDGE_SIN_LUT: [i8; WEDGE_ANGLES] = [
    0, -8, -16, -16, -32, -32, -32, -16, -16, -8, 0, 8, 16, 16, 32, 32, 32, 16, 16, 8,
];
const POS_DIST_2_BLD_WEIGHT: [u16; 128] = [
    8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11, 11,
    11, 11, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13,
    13, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16,
    16, 16, 16, 16, 16,
];
const WEDGE_CODEBOOK: [u16; MAX_WEDGE_TYPES] = [
    0o054, 0o064, 0o074, 0o144, 0o154, 0o164, 0o174, 0o244, 0o254, 0o264, 0o274, 0o344, 0o354,
    0o364, 0o374, 0o444, 0o443, 0o442, 0o441, 0o543, 0o542, 0o541, 0o644, 0o643, 0o642, 0o641,
    0o744, 0o734, 0o724, 0o714, 0o1044, 0o1034, 0o1024, 0o1014, 0o1144, 0o1134, 0o1124, 0o1114,
    0o1234, 0o1224, 0o1214, 0o1334, 0o1324, 0o1314, 0o1434, 0o1424, 0o1414, 0o1534, 0o1524, 0o1514,
    0o1645, 0o1646, 0o1647, 0o1745, 0o1746, 0o1747, 0o2045, 0o2046, 0o2047, 0o2154, 0o2164, 0o2174,
    0o2254, 0o2264, 0o2274, 0o2354, 0o2364, 0o2374,
];

const fn decode_wedge_entry(p: u16) -> (usize, usize, usize) {
    ((p >> 6) as usize, ((p >> 3) & 7) as usize, (p & 7) as usize)
}

/// The § 5.20.7.15 `interintra_mode` selecting the § 7.13.3.29 mask variant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterIntraMode {
    /// `II_DC_PRED`: constant weight 32.
    Dc,
    /// `II_V_PRED`: weights decay downward from the above edge.
    Vertical,
    /// `II_H_PRED`: weights decay rightward from the left edge.
    Horizontal,
    /// `II_SMOOTH_PRED`: weights decay along `Min(i, j)`.
    Smooth,
}

const fn master_weight(bnd: usize, dir: usize, col: usize, row: usize) -> u16 {
    let (px, py) = (
        2 * col as i32 + 1 - MASK_MASTER_SIZE as i32,
        2 * row as i32 + 1 - MASK_MASTER_SIZE as i32,
    );
    let dist = px * (WEDGE_COS_LUT[dir] as i32 >> bnd) + py * (WEDGE_SIN_LUT[dir] as i32 >> bnd);
    let d = dist.unsigned_abs() as usize;
    let w = POS_DIST_2_BLD_WEIGHT[if d < 127 { d } else { 127 }];
    (if dist >= 0 { w } else { 16 - w }) << 2
}

fn master_masks(bnd: usize, first_row: usize, len: usize) -> Box<[u8]> {
    let mut masks = vec![0u8; WEDGE_ANGLES * len];
    for ang in 0..WEDGE_ANGLES {
        let dst = &mut masks[ang * len..(ang + 1) * len];
        for (i, slot) in dst.iter_mut().enumerate() {
            let (x, y) = (i % MASK_MASTER_SIZE, first_row + i / MASK_MASTER_SIZE);
            *slot = master_weight(bnd, ang, x, y) as u8;
        }
    }
    masks.into_boxed_slice()
}

const SHARP_MASK_LEN: usize = 32 * MASK_MASTER_SIZE;
const SMOOTH_MASK_LEN: usize = MASK_MASTER_SIZE * MASK_MASTER_SIZE;

static SHARP_MASKS: std::sync::LazyLock<Box<[u8]>> =
    std::sync::LazyLock::new(|| master_masks(0, SHARP_MASK_FIRST_ROW, SHARP_MASK_LEN));
static SMOOTH_MASKS: std::sync::LazyLock<Box<[u8]>> =
    std::sync::LazyLock::new(|| master_masks(1, 0, SMOOTH_MASK_LEN));

fn wedge_window(lw: usize, lh: usize, idx: usize, sign: bool) -> Result<(&'static [u8], usize)> {
    let bad_index = ovf("interintra wedge index");
    let (dir, xo, yo) = decode_wedge_entry(*WEDGE_CODEBOOK.get(idx).ok_or(bad_index)?);
    let dir = (dir + usize::from(sign) * WEDGE_ANGLES / 2) % WEDGE_ANGLES;
    let start = |off: usize, sz: usize| {
        (MASK_MASTER_SIZE / 2)
            .checked_sub(off.saturating_mul(sz) >> 3)
            .filter(|&s| sz <= MASK_MASTER_SIZE - s)
            .ok_or(ovf("wedge mask block size"))
    };
    let (row, col) = (start(yo, lh)?, start(xo, lw)?);
    let (master, row): (&'static [u8], _) = if lw <= 16 && lh <= 16 {
        (
            &SHARP_MASKS[dir * SHARP_MASK_LEN..(dir + 1) * SHARP_MASK_LEN],
            row - SHARP_MASK_FIRST_ROW,
        )
    } else {
        (
            &SMOOTH_MASKS[dir * SMOOTH_MASK_LEN..(dir + 1) * SMOOTH_MASK_LEN],
            row,
        )
    };
    let base = row * MASK_MASTER_SIZE + col;
    let len = lh.saturating_sub(1) * MASK_MASTER_SIZE + lw;
    Ok((&master[base..base + len], dir))
}

crate::pub_getters! {
    "The strided § 7.13.3.27 wedge mask slice and row stride of a `luma_width x luma_height` block."
    fn wedge_mask_strided(lw: usize, lh: usize, idx: usize, sign: bool) -> Result<(&'static [u8], usize)> => Ok((wedge_window(lw, lh, idx, sign)?.0, MASK_MASTER_SIZE));
    "The rows of the § 7.13.3.27 wedge mask of a `luma_width x luma_height` block."
    fn wedge_mask_rows(lw: usize, lh: usize, idx: usize, sign: bool) -> Result<impl Iterator<Item = &'static [u8]>> => Ok(wedge_window(lw, lh, idx, sign)?.0.chunks(MASK_MASTER_SIZE).take(lh).map(move |row| row.get(..lw).unwrap_or_default()));
    "The 8x8 unit at luma `(x, y)` of the § 7.13.3.27 wedge mask of a `luma_width x luma_height` block."
    fn wedge_mask_unit(lw: usize, lh: usize, (idx, sign): (usize, bool), (x, y): (usize, usize)) -> Result<[u8; 64]> => {
        let (win, err) = (wedge_window(lw, lh, idx, sign)?.0, ovf("wedge mask unit position"));
        if x.saturating_add(8) > lw || y.saturating_add(8) > lh { return Err(err); }
        let mut unit = [0; 64];
        for (row, lanes) in unit.as_chunks_mut::<8>().0.iter_mut().enumerate() { *lanes = *win.get((y + row) * MASK_MASTER_SIZE + x..).and_then(<[u8]>::first_chunk).ok_or(err)?; }
        Ok(unit)
    };
    "The fifth lowest and fifth highest weights at an 8x8 luma offset. The mask is monotone along its normal, so two fixed positions per direction suffice."
    fn wedge_unit_bounds(lw: usize, lh: usize, idx: usize, sign: bool) -> Result<impl Fn(usize, usize) -> Result<[u8; 2]>> => {
        let (win, dir) = wedge_window(lw, lh, idx, sign)?;
        let (a, b) = (WEDGE_COS_LUT[dir], WEDGE_SIN_LUT[dir]);
        let fifth = |x: i8, y: i8| {
            let d = usize::from(y != 0 && 2 * x.abs() >= y.abs());
            if x < 0 { 7 - d } else { d }
        };
        let low = fifth(b, a) * MASK_MASTER_SIZE + fifth(a, b);
        Ok(move |x: usize, y: usize| {
            if x.saturating_add(8) > lw || y.saturating_add(8) > lh { return Err(ovf("wedge mask unit position")); }
            let start = y * MASK_MASTER_SIZE + x;
            Ok([win[start + low], win[start + 7 * (MASK_MASTER_SIZE + 1) - low]])
        })
    };
    "Writes the § 7.13.3.30 subsampled wedge mask of a `luma` block into packed `mask` using `backend`."
    fn wedge_mask_into_with(be: SimdBackend, mask: &mut [u8], (wid, hgt): (usize, usize), (lw, lh): (usize, usize), (idx, sign): (usize, bool), (sx, sy): (u32, u32)) -> Result<()> => {
        let (win, sy) = (wedge_window(lw, lh, idx, sign)?.0, if sx == 0 { 0 } else { sy });
        let fits = wid > 0 && (wid << sx) <= lw && (hgt << sy) <= lh && (sx == 0 || wid.is_multiple_of(4));
        let mask = mask.get_mut(..wid * hgt).filter(|_| fits).ok_or(ovf("wedge plane mask size"))?;
        if sx == 0 {
            for (row, src) in mask.chunks_exact_mut(wid).zip(win.chunks(MASK_MASTER_SIZE)) {
                row.copy_from_slice(&src[..wid]); // splot-copy-ok: wedge mask row from the master mask
            }
        } else { crate::blend_mask::subsample_mask_with(be, win, MASK_MASTER_SIZE, mask, wid, sy); }
        Ok(())
    };
}

macro_rules! with_bawp_kernel {
    ($kernel:expr, $apply:ident => $body:expr) => {
        match $kernel {
            BawpKernel::Generic(be) => splot_core::with_simd!(be, simd => {
                let $apply = |rows: &mut [_], geom, params| -> crate::Result<()> { apply_bawp_simd(simd, rows, geom, params); Ok(()) };
                $body
            }),
            #[cfg(target_arch = "x86_64")]
            BawpKernel::Avx2(tok, kind) => {
                let $apply = |rows: &mut [_], geom, params| apply_bawp_avx2(tok, kind, rows, geom, params);
                $body
            }
            #[cfg(target_arch = "aarch64")]
            BawpKernel::Neon(tok, kind) => {
                let $apply = |rows: &mut [_], geom, params| apply_bawp_neon(tok, kind, rows, geom, params);
                $body
            }
        }
    };
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    crate::pub_getters! {
        "Blends intra prediction over in-storage inter prediction with the § 7.13.3.29 smooth mask."
        fn blend_smooth_interintra_rect_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, mode: InterIntraMode, intra: &[T]) -> Result<()> => {
            let (rc, target) = self.interintra_target_rect(pl, x, y, sz, intra.len())?;
            let wts = II_SCALED_WEIGHTS.get(usize::from(6u8.saturating_sub(sz.log2_width().max(sz.log2_height())))).ok_or(ovf("interintra mask block size"))?;
            let (base, col): (&[u8; 64], bool) = match mode { InterIntraMode::Dc => (&[32; 64], false), InterIntraMode::Vertical => (&[0; 64], true), InterIntraMode::Horizontal => (wts, false), InterIntraMode::Smooth => (wts, true) };
            target.blend_interintra_block(be, rc, sz.width(), intra, (&base[..], 0, col.then_some(&wts[..])), wts.iter().map(move |&wt| (&base[..], if col { wt } else { 0 })))
        };
        "Blends intra prediction over in-storage inter prediction with the § 7.13.3.27 wedge mask."
        fn blend_wedge_interintra_rect_with(&mut self, be: SimdBackend, pl: PlaneId, x: usize, y: usize, sz: IntraRectBlockSize, lw: usize, lh: usize, idx: usize, sx: u32, sy: u32, intra: &[T]) -> Result<()> => {
            let (rc, target) = self.interintra_target_rect(pl, x, y, sz, intra.len())?;
            let (wid, hgt) = (sz.width(), sz.height());
            if sx == 0 {
                if wid > lw || hgt > lh { return Err(ovf("interintra wedge mask size")); }
                let (win, _) = wedge_window(lw, lh, idx, false)?;
                return target.blend_interintra_block(be, rc, wid, intra, (win, MASK_MASTER_SIZE, None), win.chunks(MASK_MASTER_SIZE).map(|row| (row, 0)));
            }
            let area = wid * hgt;
            let mut run = |mask: &mut [u8]| -> Result<()> { wedge_mask_into_with(be, mask, (wid, hgt), (lw, lh), (idx, false), (sx, sy))?; target.blend_interintra_block(be, rc, wid, intra, (mask, wid, None), mask.chunks_exact(wid).map(|row| (row, 0))) };
            if area <= 256 { let mut small = [0; 256]; run(&mut small[..area]) } else { let mut mask = [0; 32 * 64]; run(mask.get_mut(..area).ok_or(ovf("interintra wedge mask size"))?) }
        };
        "Applies AV2 § 7.13.3.25 BAWP `Clip1((orig * alpha + beta) >> 8)` in place over `rect`."
        fn apply_bawp_rect_with(&mut self, be: SimdBackend, pl: PlaneId, rc: crate::PlaneRect, alpha: i16, beta: i32) -> Result<()> => {
            let max = i32::from(self.info().bit_depth().max_sample());
            let target = self.plane_mut(pl)?;
            let sz = target.storage_size();
            if rc.x() >= sz.width() || rc.y() >= sz.height() { return Ok(()); }
            let rc = target.clamp_rect_to_storage(rc)?;
            let (st, wid, hgt) = (target.stride_samples(), rc.width(), rc.height());
            if !wid.is_multiple_of(4) { return Err(ovf("bawp rectangle width")); }
            let first = target.band_row(rc.y(), hgt)? * st + rc.x();
            let rows = target.samples.get_mut(first..first + (hgt - 1) * st + wid).ok_or(ovf("bawp rectangle rows"))?;
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = be.avx512_v4()
                && wid >= 16
            {
                if max == 255
                    && wid >= 32
                    && wid.is_multiple_of(32)
                    && let Some(bytes) = T::u8_slice_mut(&mut *rows)
                    && crate::avx512_v4::bawp_u8(v4, bytes, st, wid, hgt, alpha, beta)
                {
                    return Ok(());
                }
                if wid.is_multiple_of(16)
                    && let Some(words) = T::u16_slice_mut(&mut *rows)
                    && crate::avx512_v4::bawp_u16(v4, words, st, wid, hgt, alpha, beta, max)
                {
                    return Ok(());
                }
            }
            with_bawp_kernel!(BawpKernel::select::<T>(be, wid, hgt, max), apply => apply(rows, (st, wid), (alpha, beta, max)))
        };
    }
    fn interintra_target_rect(
        &mut self,
        pl: PlaneId,
        x: usize,
        y: usize,
        sz: IntraRectBlockSize,
        len: usize,
    ) -> Result<(crate::PlaneRect, &mut CurrentFramePlane<T>)> {
        let rc = checked_sample_block_rect(x, y, sz, len)?;
        let target = self.plane_mut(pl)?;
        Ok((target.clamp_rect_to_storage(rc)?, target))
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn blend_interintra_block<'m>(
        &mut self,
        be: SimdBackend,
        rc: crate::PlaneRect,
        intra_st: usize,
        intra: &[T],
        raw_mask: (&[u8], usize, Option<&[u8]>),
        masks: impl Iterator<Item = (&'m [u8], u8)>,
    ) -> Result<()> {
        let (err, st, wid, hgt) = (
            ovf("interintra blend rows"),
            self.stride_samples(),
            rc.width(),
            rc.height(),
        );
        let first = self.band_row(rc.y(), hgt)? * st + rc.x();
        let rows = self
            .samples
            .get_mut(first..first + (hgt - 1) * st + wid)
            .ok_or(err)?;
        let intra = intra
            .get(..(hgt - 1) * intra_st + wid)
            .filter(|_| intra_st >= wid)
            .ok_or(err)?;
        #[cfg(not(target_arch = "x86_64"))]
        let _ = raw_mask;
        if let (Some(rows), Some(intra)) = (T::u8_slice_mut(&mut *rows), T::u8_slice(intra)) {
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = be.avx512_v4()
                && wid >= 32
                && wid.is_multiple_of(32)
                && crate::avx512_v4::interintra_u8_block(
                    v4,
                    rows,
                    st,
                    intra,
                    intra_st,
                    (wid, hgt),
                    raw_mask,
                )
            {
                return Ok(());
            }
            splot_core::with_simd!(be, simd => blend_interintra_rows::<_, _, 16>(simd, (rows, st), (intra, intra_st), wid, masks, blend_interintra_u8));
        } else if let (Some(rows), Some(intra)) = (T::u16_slice_mut(rows), T::u16_slice(intra)) {
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = be.avx512_v4()
                && wid >= 32
                && wid.is_multiple_of(32)
                && crate::avx512_v4::interintra_u16_block(
                    v4,
                    rows,
                    st,
                    intra,
                    intra_st,
                    (wid, hgt),
                    raw_mask,
                )
            {
                return Ok(());
            }
            splot_core::with_simd!(be, simd => blend_interintra_rows::<_, _, 8>(simd, (rows, st), (intra, intra_st), wid, masks, blend_interintra_u16));
        }
        Ok(())
    }
}

#[inline]
fn blend_interintra_rows<'m, S: Simd, P: Copy + Default, const N: usize>(
    simd: S,
    (rows, st): (&mut [P], usize),
    (intra, intra_st): (&[P], usize),
    wid: usize,
    masks: impl Iterator<Item = (&'m [u8], u8)>,
    chunk: impl Fn(S, &mut [P; N], &[P; N], ([u8; N], u8)),
) {
    splot_core::in_scope!(simd, {
        for ((row, intra), (mask, floor)) in
            rows.chunks_mut(st).zip(intra.chunks(intra_st)).zip(masks)
        {
            let (Some(row), Some(intra), Some(mask)) =
                (row.get_mut(..wid), intra.get(..wid), mask.get(..wid))
            else {
                return;
            };
            let ((rows, row_t), (intras, intra_t), (masks, mask_t)) = (
                row.as_chunks_mut::<N>(),
                intra.as_chunks::<N>(),
                mask.as_chunks::<N>(),
            );
            for ((r, i), m) in rows.iter_mut().zip(intras).zip(masks) {
                chunk(simd, r, i, (*m, floor));
            }
            let tail = row_t.len();
            if tail != 0 {
                let (mut r, mut i, mut m) = ([P::default(); N], [P::default(); N], [0; N]);
                r[..tail].copy_from_slice(row_t); // splot-copy-ok: zero-padded last chunk of an interintra row
                i[..tail].copy_from_slice(intra_t); // splot-copy-ok: zero-padded last chunk of an interintra row
                m[..tail].copy_from_slice(mask_t); // splot-copy-ok: zero-padded last chunk of an interintra mask row
                chunk(simd, &mut r, &i, (m, floor));
                row_t.copy_from_slice(&r[..tail]); // splot-copy-ok: blended last chunk back into the frame row
            }
        }
    });
}

#[expect(clippy::inline_always, reason = "interintra blend inner SIMD chunk")]
#[inline(always)]
fn blend_interintra_u8<S: Simd>(
    simd: S,
    row: &mut [u8; 16],
    intra: &[u8; 16],
    (mask, floor): ([u8; 16], u8),
) {
    let mask = u8x16::load_array(simd, mask).max(u8x16::splat(simd, floor));
    let (ilo, ihi) = mask.widening_mul(u8x16::load_array_ref(simd, intra));
    let (elo, ehi) = (u8x16::splat(simd, 64) - mask).widening_mul(u8x16::load_array_ref(simd, row));
    let rnd = |a: u16x8<S>, b: u16x8<S>| (a + b + 32) >> 6;
    *row = rnd(ilo, elo).narrow(rnd(ihi, ehi)).to_array();
}

#[expect(clippy::inline_always, reason = "interintra blend inner SIMD chunk")]
#[inline(always)]
fn blend_interintra_u16<S: Simd>(
    simd: S,
    row: &mut [u16; 8],
    intra: &[u16; 8],
    (mask, floor): ([u8; 8], u8),
) {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&mask); // splot-copy-ok: eight mask bytes into one vector
    let (mask, _) = u8x16::load_array(simd, bytes)
        .max(u8x16::splat(simd, floor))
        .widen();
    let (intra, inter) = (
        u16x8::load_array_ref(simd, intra),
        u16x8::load_array_ref(simd, row),
    );
    *row = ((mask * intra + (u16x8::splat(simd, 64) - mask) * inter + 32) >> 6).to_array();
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn bawp_u8_avx2(
        tok: Avx2,
        rows: &mut [u8],
        st: usize,
        geometry: (usize, BawpByteRows),
        alpha: i16,
        beta: i32,
    ) {
        use core::arch::x86_64::*;
        use fearless_simd::{SimdFrom, u8x16};
        let (wid, kind) = geometry;
        let (alpha, beta) = (
            _mm256_set1_epi32(i32::from(alpha as u16)),
            _mm256_set1_epi32(beta),
        );
        let scale = |src: __m128i| -> [u8; 16] {
            let half = |lanes: __m128i| {
                _mm256_srai_epi32::<8>(_mm256_add_epi32(
                    _mm256_madd_epi16(_mm256_cvtepu8_epi32(lanes), alpha),
                    beta,
                ))
            };
            let words = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(
                half(src),
                half(_mm_srli_si128::<8>(src)),
            ));
            u8x16::simd_from(
                tok,
                _mm_packus_epi16(
                    _mm256_castsi256_si128(words),
                    _mm256_extracti128_si256::<1>(words),
                ),
            )
            .into()
        };
        let mut rest = rows;
        match kind {
            BawpByteRows::Four => {
                while !rest.is_empty() {
                    let lane = |idx| {
                        rest.get(idx * st..)
                            .and_then(<[u8]>::first_chunk::<4>)
                            .map_or(0, |&src| i32::from_le_bytes(src))
                    };
                    rest = publish_rows::<u8, 4>(
                        &scale(_mm_setr_epi32(lane(0), lane(1), lane(2), lane(3))),
                        rest,
                        st,
                    );
                }
            }
            BawpByteRows::Eight => {
                while !rest.is_empty() {
                    let lane = |idx| {
                        rest.get(idx * st..)
                            .and_then(<[u8]>::first_chunk::<8>)
                            .map_or(0, |&src| i64::from_le_bytes(src))
                    };
                    rest =
                        publish_rows::<u8, 8>(&scale(_mm_set_epi64x(lane(1), lane(0))), rest, st);
                }
            }
            BawpByteRows::Wide => {
                for line in rest.chunks_mut(st) {
                    for lanes in line
                        .get_mut(..wid)
                        .unwrap_or_default()
                        .as_chunks_mut::<16>()
                        .0
                    {
                        *lanes = scale(u8x16::from_slice(tok, lanes).into());
                    }
                }
            }
        }
    }
);

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn bawp_u16_avx2(
        tok: Avx2,
        rows: &mut [u16],
        st: usize,
        geometry: (usize, BawpByteRows),
        alpha: i16,
        beta: i32,
        max: i32,
    ) {
        use core::arch::x86_64::*;
        use fearless_simd::{SimdFrom, u16x8};
        let (wid, kind) = geometry;
        let (alpha_v, beta_v) = (_mm256_set1_epi32(i32::from(alpha)), _mm256_set1_epi32(beta));
        let (zero, max_v) = (_mm256_setzero_si256(), _mm256_set1_epi32(max));
        let scale = |src: __m128i| -> [u16; 8] {
            let v = _mm256_cvtepu16_epi32(src);
            let scaled =
                _mm256_srai_epi32::<8>(_mm256_add_epi32(_mm256_mullo_epi32(v, alpha_v), beta_v));
            let clamped = _mm256_min_epi32(_mm256_max_epi32(scaled, zero), max_v);
            let packed = _mm_packus_epi32(
                _mm256_castsi256_si128(clamped),
                _mm256_extracti128_si256::<1>(clamped),
            );
            u16x8::simd_from(tok, packed).into()
        };
        let mut rest = rows;
        match kind {
            BawpByteRows::Four => {
                while !rest.is_empty() {
                    let lane = |idx| {
                        rest.get(idx * st..)
                            .and_then(<[u16]>::first_chunk::<4>)
                            .map_or(0i64, |&src| {
                                i64::from(src[0])
                                    | (i64::from(src[1]) << 16)
                                    | (i64::from(src[2]) << 32)
                                    | (i64::from(src[3]) << 48)
                            })
                    };
                    let out = scale(_mm_set_epi64x(lane(1), lane(0)));
                    if let Some(s) = rest.first_chunk_mut::<4>() {
                        *s = [out[0], out[1], out[2], out[3]];
                    }
                    if let Some(s) = rest.get_mut(st..).and_then(<[u16]>::first_chunk_mut::<4>) {
                        *s = [out[4], out[5], out[6], out[7]];
                    }
                    rest = rest.get_mut(2 * st..).unwrap_or_default();
                }
            }
            BawpByteRows::Eight | BawpByteRows::Wide => {
                for line in rest.chunks_mut(st) {
                    for lanes in line
                        .get_mut(..wid)
                        .unwrap_or_default()
                        .as_chunks_mut::<8>()
                        .0
                    {
                        *lanes = scale(u16x8::load_array_ref(tok, lanes).into());
                    }
                }
            }
        }
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline]
    fn bawp_u8_neon(
        tok: Neon,
        rows: &mut [u8],
        st: usize,
        geometry: (usize, BawpByteRows),
        alpha: i16,
        beta: i32,
    ) {
        use core::arch::aarch64::{
            vcombine_u16, vcreate_u8, vdupq_n_s32, vget_high_u8, vget_lane_u64, vget_low_s16,
            vget_low_u8, vmlal_high_n_s16, vmlal_n_s16, vmovl_u8, vqmovn_high_u16, vqmovn_u16,
            vqmovun_s32, vreinterpret_u64_u8, vreinterpretq_s16_u16, vshrq_n_s32,
        };
        use fearless_simd::{SimdFrom, u8x16};
        let (wid, kind) = geometry;
        let beta_v = vdupq_n_s32(beta);
        let scale8 = |src| {
            let px = vreinterpretq_s16_u16(vmovl_u8(src));
            let lo = vshrq_n_s32::<8>(vmlal_n_s16(beta_v, vget_low_s16(px), alpha));
            let hi = vshrq_n_s32::<8>(vmlal_high_n_s16(beta_v, px, alpha));
            vcombine_u16(vqmovun_s32(lo), vqmovun_s32(hi))
        };
        match kind {
            BawpByteRows::Four => {
                let mut rest = rows;
                while let Some(r0) = rest.first_chunk::<4>().copied() {
                    if let Some(r1) = rest.get(st..).and_then(<[u8]>::first_chunk::<4>).copied() {
                        let packed = u64::from(u32::from_ne_bytes(r0))
                            | (u64::from(u32::from_ne_bytes(r1)) << 32);
                        let out = vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovn_u16(scale8(
                            vcreate_u8(packed),
                        ))));
                        if let Some(d0) = rest.first_chunk_mut::<4>() {
                            *d0 = (out as u32).to_ne_bytes();
                        }
                        if let Some(d1) = rest.get_mut(st..).and_then(<[u8]>::first_chunk_mut::<4>)
                        {
                            *d1 = ((out >> 32) as u32).to_ne_bytes();
                        }
                        rest = rest.get_mut(2 * st..).unwrap_or_default();
                    } else {
                        let out = vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovn_u16(scale8(
                            vcreate_u8(u64::from(u32::from_ne_bytes(r0))),
                        ))));
                        if let Some(d0) = rest.first_chunk_mut::<4>() {
                            *d0 = (out as u32).to_ne_bytes();
                        }
                        break;
                    }
                }
            }
            BawpByteRows::Eight => {
                for line in rows.chunks_mut(st) {
                    if let Some(lanes) = line.first_chunk_mut::<8>() {
                        let src = vcreate_u8(u64::from_ne_bytes(*lanes));
                        let out = vget_lane_u64::<0>(vreinterpret_u64_u8(vqmovn_u16(scale8(src))));
                        *lanes = out.to_ne_bytes();
                    }
                }
            }
            BawpByteRows::Wide => {
                for line in rows.chunks_mut(st) {
                    for lanes in line
                        .get_mut(..wid)
                        .unwrap_or_default()
                        .as_chunks_mut::<16>()
                        .0
                    {
                        let v = u8x16::load_array_ref(tok, lanes).into();
                        let lo = vqmovn_u16(scale8(vget_low_u8(v)));
                        let out = vqmovn_high_u16(lo, scale8(vget_high_u8(v)));
                        u8x16::simd_from(tok, out).store_array(lanes);
                    }
                }
            }
        }
    }
);

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline]
    fn bawp_u16_neon(
        tok: Neon,
        rows: &mut [u16],
        st: usize,
        geometry: (usize, BawpByteRows),
        alpha: i16,
        beta: i32,
        max: u16,
    ) {
        use core::arch::aarch64::{
            vcombine_u16, vcreate_s16, vdup_n_u16, vdupq_n_s32, vdupq_n_u16, vget_lane_u64,
            vget_low_s16, vmin_u16, vminq_u16, vmlal_high_n_s16, vmlal_n_s16, vqmovun_s32,
            vreinterpret_u64_u16, vreinterpretq_s16_u16, vshrq_n_s32,
        };
        use fearless_simd::{SimdFrom, u16x8};
        let (wid, kind) = geometry;
        let (beta_v, max_q, max_d) = (vdupq_n_s32(beta), vdupq_n_u16(max), vdup_n_u16(max));
        let scale8 = |src: &[u16; 8]| {
            let px = vreinterpretq_s16_u16(u16x8::load_array_ref(tok, src).into());
            let lo = vshrq_n_s32::<8>(vmlal_n_s16(beta_v, vget_low_s16(px), alpha));
            let hi = vshrq_n_s32::<8>(vmlal_high_n_s16(beta_v, px, alpha));
            u16x8::simd_from(
                tok,
                vminq_u16(vcombine_u16(vqmovun_s32(lo), vqmovun_s32(hi)), max_q),
            )
        };
        match kind {
            BawpByteRows::Four => {
                for line in rows.chunks_mut(st) {
                    if let Some(lanes) = line.first_chunk_mut::<4>() {
                        let packed = u64::from(lanes[0])
                            | (u64::from(lanes[1]) << 16)
                            | (u64::from(lanes[2]) << 32)
                            | (u64::from(lanes[3]) << 48);
                        let res = vshrq_n_s32::<8>(vmlal_n_s16(beta_v, vcreate_s16(packed), alpha));
                        let out = vget_lane_u64::<0>(vreinterpret_u64_u16(vmin_u16(
                            vqmovun_s32(res),
                            max_d,
                        )));
                        *lanes = [
                            out as u16,
                            (out >> 16) as u16,
                            (out >> 32) as u16,
                            (out >> 48) as u16,
                        ];
                    }
                }
            }
            BawpByteRows::Eight | BawpByteRows::Wide => {
                for line in rows.chunks_mut(st) {
                    for lanes in line
                        .get_mut(..wid)
                        .unwrap_or_default()
                        .as_chunks_mut::<8>()
                        .0
                    {
                        scale8(lanes).store_array(lanes);
                    }
                }
            }
        }
    }
);

#[cfg(test)]
#[path = "workspace_bawp_tests.rs"]
mod bawp_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneRect, PlaneSize};

    fn ii_weight(mode: InterIntraMode, i: usize, j: usize, scale: usize) -> u16 {
        let idx = match mode {
            InterIntraMode::Dc => return 32,
            InterIntraMode::Vertical => i * scale,
            InterIntraMode::Horizontal => j * scale,
            InterIntraMode::Smooth => i.min(j) * scale,
        };
        u16::from(II_WEIGHTS_1D[idx.min(II_WEIGHTS_1D.len() - 1)])
    }
    fn wedge_plane(
        lw: usize,
        lh: usize,
        idx: usize,
        sign: bool,
        (sx, sy): (u32, u32),
        x: usize,
        y: usize,
    ) -> u16 {
        let ((dir, xo, yo), sy, mut sum) = (decode_wedge_entry(WEDGE_CODEBOOK[idx]), sy.min(sx), 0);
        for dy in 0..=sy as usize {
            for dx in 0..=sx as usize {
                let base = master_weight(
                    usize::from(lw > 16 || lh > 16),
                    dir,
                    MASK_MASTER_SIZE / 2 + (x << sx) + dx - ((xo * lw) >> 3),
                    MASK_MASTER_SIZE / 2 + (y << sy) + dy - ((yo * lh) >> 3),
                );
                sum += i32::from(if sign { 64 - base } else { base });
            }
        }
        crate::math::round2_i32(sum, sx + sy) as u16
    }
    fn pat_val(pat: u8, i: usize, max: u16, seed: u32) -> u16 {
        match pat {
            0 => 0,
            1 => max,
            2 => max * u16::from(i & 1 != 0),
            _ => {
                (((i as u32).wrapping_mul(2_654_435_761) ^ (seed * 40_503)) >> 7) as u16 % (max + 1)
            }
        }
    }
    fn mk_ws<T: ReconSample>(
        bd: BitDepth,
        (w, h): (usize, usize),
        pat: u8,
        seed: u32,
    ) -> (CurrentFrameWorkspace<T>, Vec<u16>) {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bd,
            PixelFormat::Monochrome,
            PlaneSize::new(w, h).unwrap(),
            PlaneRect::new(0, 0, w, h).unwrap(),
        )
        .unwrap();
        let (mut ws, samples): (_, Vec<u16>) = (
            CurrentFrameWorkspace::new(info, T::default()).unwrap(),
            (0..w * h)
                .map(|i| pat_val(pat, i, bd.max_sample(), seed))
                .collect(),
        );
        for (i, &s) in samples.iter().enumerate() {
            ws.set_reconstructed_sample(PlaneId::Y, i % w, i / w, T::try_from_u16(s).unwrap())
                .unwrap();
        }
        (ws, samples)
    }
    fn assert_plane<T: ReconSample>(ws: &CurrentFrameWorkspace<T>, fw: usize, want: &[u16]) {
        for (i, &w) in want.iter().enumerate() {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, i % fw, i / fw)
                    .unwrap()
                    .to_u16(),
                w
            );
        }
    }

    #[test]
    fn wedge_masks_and_weight_tables_match_oracle() {
        let (be, mut mask) = (crate::test_backend(), vec![0; 64 * 64]);
        assert_eq!(
            (II_WEIGHTS_1D[0], II_WEIGHTS_1D[18], II_WEIGHTS_1D[127]),
            (60, 32, 1)
        );
        assert!(II_WEIGHTS_1D.windows(2).all(|p| p[0] >= p[1]));
        for (lw, lh) in [(8, 8), (16, 8), (16, 16), (32, 16), (64, 64)] {
            for idx in (0..MAX_WEDGE_TYPES).step_by(7) {
                for sign in [false, true] {
                    let rows: Vec<&[u8]> = wedge_mask_rows(lw, lh, idx, sign).unwrap().collect();
                    assert_eq!(rows.len(), lh);
                    for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                        let (mw, mh) = (lw >> sx, lh >> sy);
                        wedge_mask_into_with(be, &mut mask, (mw, mh), (lw, lh), (idx, sign), sub)
                            .unwrap();
                        for row in 0..mh {
                            for col in 0..mw {
                                assert_eq!(
                                    u16::from(mask[row * mw + col]),
                                    wedge_plane(lw, lh, idx, sign, sub, col, row)
                                );
                                if sx == 0 {
                                    assert_eq!(rows[row][col], mask[row * mw + col]);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            wedge_mask_rows(8, 8, MAX_WEDGE_TYPES, false).is_err()
                && wedge_mask_rows(128, 128, 0, false).is_err()
                && wedge_mask_into_with(be, &mut mask[..63], (8, 8), (8, 8), (0, false), (0, 0))
                    .is_err()
                && wedge_mask_into_with(be, &mut mask, (8, 8), (8, 8), (0, false), (1, 1)).is_err()
        );
    }

    fn check_blends_and_bawp<T: ReconSample>(bd: BitDepth) {
        let (be, max) = (crate::test_backend(), bd.max_sample());
        let apply_blend = |want: &mut [u16],
                           intra: &[u16],
                           (fw, bw): (usize, usize),
                           (ox, oy, rw, rh),
                           weight: &dyn Fn(usize, usize) -> u16| {
            for row in 0..rh {
                for col in 0..rw {
                    let (wt, at) = (u32::from(weight(row, col)), (oy + row) * fw + ox + col);
                    want[at] = ((wt * u32::from(intra[row * bw + col])
                        + (64 - wt) * u32::from(want[at])
                        + 32)
                        >> 6) as u16;
                }
            }
        };
        for (lw2, lh2) in [(2, 2), (2, 4), (3, 3), (4, 3), (4, 5), (5, 5), (6, 4)] {
            let sz = IntraRectBlockSize::new(lw2, lh2).unwrap();
            let (bw, bh) = (sz.width(), sz.height());
            for pat in 0..4u8 {
                let intra: Vec<u16> = (0..bw * bh).map(|i| pat_val(pat, i + 1, max, 9)).collect();
                let intra_t: Vec<T> = intra.iter().map(|&s| T::try_from_u16(s).unwrap()).collect();
                for (frame, ox, oy) in [((bw + 5, bh + 3), 3, 2), ((bw + 2, bh - 1), 3, 1)] {
                    let (rw, rh) = (bw.min(frame.0 - ox), bh.min(frame.1 - oy));
                    for (idx, mode) in [
                        InterIntraMode::Dc,
                        InterIntraMode::Vertical,
                        InterIntraMode::Horizontal,
                        InterIntraMode::Smooth,
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let (mut ws, mut want) = mk_ws::<T>(bd, frame, pat, idx as u32);
                        ws.blend_smooth_interintra_rect_with(
                            be,
                            PlaneId::Y,
                            ox,
                            oy,
                            sz,
                            mode,
                            &intra_t,
                        )
                        .unwrap();
                        apply_blend(
                            &mut want,
                            &intra,
                            (frame.0, bw),
                            (ox, oy, rw, rh),
                            &|r, c| ii_weight(mode, r, c, 128 / bw.max(bh)),
                        );
                        assert_plane(&ws, frame.0, &want);
                    }
                    let (sx, sy) = [(0, 0), (1, 0), (1, 1)][(bw + bh + usize::from(pat)) % 3];
                    let (lw, lh) = (bw << sx, bh << sy);
                    if [8, 16, 32, 64].contains(&lw) && [8, 16, 32, 64].contains(&lh) {
                        let idx = (bw + bh + usize::from(pat) * 13) % MAX_WEDGE_TYPES;
                        let (mut ws, mut want) = mk_ws::<T>(bd, frame, pat, idx as u32);
                        ws.blend_wedge_interintra_rect_with(
                            be,
                            PlaneId::Y,
                            ox,
                            oy,
                            sz,
                            lw,
                            lh,
                            idx,
                            sx,
                            sy,
                            &intra_t,
                        )
                        .unwrap();
                        apply_blend(
                            &mut want,
                            &intra,
                            (frame.0, bw),
                            (ox, oy, rw, rh),
                            &|r, c| wedge_plane(lw, lh, idx, false, (sx, sy), c, r),
                        );
                        assert_plane(&ws, frame.0, &want);
                    }
                }
            }
        }
        let mut backends = vec![be];
        if let Ok(sse2) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Sse2)
            && sse2 != be
        {
            backends.push(sse2);
        }
        let bawp_ref = |val: u16, alpha: i16, beta: i32| {
            ((i32::from(val) * i32::from(alpha) + beta) >> 8).clamp(0, i32::from(max)) as u16
        };
        for (bw, bh) in [
            (2, 4),
            (4, 3),
            (4, 4),
            (6, 8),
            (8, 3),
            (8, 4),
            (12, 5),
            (16, 8),
            (18, 3),
            (20, 3),
            (24, 3),
            (28, 3),
            (32, 2),
        ] {
            for (pat, (alpha, beta)) in [
                (0, (256, -128)),
                (1, (320, -9000)),
                (2, (-48, 70_000)),
                (3, (511, 3)),
                (3, (0, 1 << 24)),
                (3, (0, -256)),
            ] {
                let frame = (bw + 3, bh + 1);
                for &b in &backends {
                    let (mut ws, mut want) = mk_ws::<T>(bd, frame, pat, bw as u32);
                    let ok = ws
                        .apply_bawp_rect_with(
                            b,
                            PlaneId::Y,
                            PlaneRect::new(3, 1, bw + 4, bh).unwrap(),
                            alpha,
                            beta,
                        )
                        .is_ok();
                    assert_eq!(ok, bw.is_multiple_of(4));
                    if ok {
                        for (idx, val) in want.iter_mut().enumerate() {
                            if idx % frame.0 >= 3 && idx / frame.0 >= 1 {
                                *val = bawp_ref(*val, alpha, beta);
                            }
                        }
                        let st = bw + 3;
                        let mut buf: Vec<T> = (0..bh * st)
                            .map(|i| T::try_from_u16(pat_val(pat, i, max, bw as u32)).unwrap())
                            .collect();
                        let exp: Vec<u16> = buf
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                if i % st < bw {
                                    bawp_ref(v.to_u16(), alpha, beta)
                                } else {
                                    v.to_u16()
                                }
                            })
                            .collect();
                        with_bawp_kernel!(BawpKernel::Generic(b), apply => {
                            apply(&mut buf, (st, bw), (alpha, beta, i32::from(max))).unwrap();
                        });
                        assert_eq!(buf.iter().map(|v| v.to_u16()).collect::<Vec<_>>(), exp);
                    }
                    assert_plane(&ws, frame.0, &want);
                }
            }
        }
    }

    #[test]
    fn interintra_blends_extremes_overhang_and_bawp_match_oracle() {
        check_blends_and_bawp::<u8>(BitDepth::Eight);
        check_blends_and_bawp::<u16>(BitDepth::Ten);
    }
}
