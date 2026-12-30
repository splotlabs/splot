// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.19 CCSO (Cross-Component Sample Offset) SIMD unit filter primitives.

use fearless_simd::{Simd, SimdBase, i8x32, i16x16, prelude::*, u8x16, u8x32, u16x16};
use splot_core::simd::SimdBackend;

use crate::ReconSample;

#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(target_arch = "aarch64")]
mod neon;

/// Maximum LUT entry count across all AV2 CCSO edge/band configurations (`3 * 3 * 8 <= 80`).
pub const CCSO_LUT_LEN: usize = 80;

/// AV2 § 7.19 base CCSO sample offset table.
pub const CCSO_OFFSET: [i32; 8] = [0, 1, -1, 3, -3, 7, -7, -10];

const CCSO_LANES: usize = 16;
const GROUP: usize = 2 * CCSO_LANES;

/// Per-plane CCSO row filter parameters unpacked from the frame header.
#[derive(Clone, Copy, Debug)]
pub struct CcsoRowConfig {
    /// Horizontal luma-to-plane subsampling shift (`0` or `1`).
    pub sub_x: usize,
    /// Two-interval edge classification mode (`ccso_edge_clf`).
    pub edge_clf: bool,
    /// Quantization step for luma tap differences.
    pub quant_step: i32,
    /// Number of edge intervals (`1`, `2`, or `3`).
    pub max_edge_interval: usize,
    /// Number of luma intensity bands.
    pub max_band: usize,
    /// Horizontal/vertical luma tap offsets `(dx, dy)` for the two edge taps.
    pub sample_offsets: [(isize, isize); 2],
    /// Maximum output sample value (`(1 << bit_depth) - 1`).
    pub max_sample: i32,
    /// Right shift converting a luma sample to its band index.
    pub band_shift: u8,
    /// Pre-scaled signed `i8` offset LUT stored as raw bytes for SIMD swizzles.
    pub offset_lut: [u8; CCSO_LUT_LEN],
    /// Active 16-entry LUT blocks (`1..=5`).
    pub lut_blocks: usize,
}

/// Strided destination and deblocked-luma views for [`ccso_filter_unit_with`].
#[derive(Debug)]
pub struct CcsoUnitPlanes<'a, D, L> {
    /// Mutable destination plane rows starting at `dst_origin_y` with row stride `dst_stride`.
    pub dst: &'a mut [D],
    /// Destination `(width, stride, origin_y)` in samples/rows.
    pub dst_geom: (usize, usize, usize),
    /// Deblocked luma samples starting at `luma_origin_y` with row stride `luma_stride`.
    pub luma: &'a [L],
    /// Luma `(width, stride, origin_y, rows)` in samples/rows.
    pub luma_geom: (usize, usize, usize, usize),
}

type CcsoUnitBounds = (
    (usize, usize),
    (usize, usize),
    (usize, usize),
    (usize, usize),
    usize,
    bool,
);

/// One deblocked luma read after tile or frame extension, before CDEF.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CcsoLuma {
    /// Luma column.
    pub x: usize,
    /// Luma row.
    pub y: usize,
    /// Native sample value.
    pub value: u16,
}

/// One § 7.19.1 CCSO lookup in the SIMD filter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct CcsoSample {
    /// Destination value after CDEF, before the offset.
    pub input: u16,
    /// Center of the luma classifier.
    pub center: CcsoLuma,
    /// Luma reads in classifier order. Absent for band-only filtering.
    pub taps: Option<[CcsoLuma; 2]>,
    /// Right shift of the center value for the band.
    pub band_shift: u8,
    /// Number of bands per edge class pair.
    pub bands: usize,
    /// Intervals per edge. One for band-only, two or three otherwise.
    pub intervals: usize,
    /// Edge difference threshold when taps are present.
    pub quant_step: i32,
    /// Actual lookup index in (class 0, class 1, band) order.
    pub index: u8,
    /// Signed offset in destination sample units after scaling.
    pub offset: i8,
}

/// Selects one output position for inspection during CCSO filtering.
pub struct CcsoProbe {
    x: usize,
    y: usize,
    sample: Option<CcsoSample>,
}

impl CcsoProbe {
    /// Selects native destination coordinates.
    #[must_use]
    pub const fn new(x: usize, y: usize) -> Self {
        Self { x, y, sample: None }
    }

    /// Returns the last successful call's observation if the unit included the point.
    #[must_use]
    pub const fn sample(&self) -> Option<CcsoSample> {
        self.sample
    }
}
/// Applies [`ccso_filter_unit_with`] and observes one lane if selected.
/// Invalid geometry returns false and clears the previous observation.
#[expect(
    clippy::too_many_arguments,
    reason = "same inputs as ccso_filter_unit_with"
)]
pub fn ccso_filter_unit_observed_with<D: ReconSample, L: ReconSample>(
    backend: SimdBackend,
    planes: &mut CcsoUnitPlanes<'_, D, L>,
    y_range: (usize, usize),
    x_range: (usize, usize),
    luma_y_clamp: (usize, usize),
    tile_clamp: (usize, usize),
    sub_y: usize,
    bo_only: bool,
    config: &CcsoRowConfig,
    probe: Option<&mut CcsoProbe>,
) -> bool {
    let Some(probe) = probe else {
        return ccso_filter_unit_with(
            backend,
            planes,
            y_range,
            x_range,
            luma_y_clamp,
            tile_clamp,
            sub_y,
            bo_only,
            config,
        );
    };
    probe.sample = None;
    let bounds = (y_range, x_range, luma_y_clamp, tile_clamp, sub_y, bo_only);
    let valid = filter_unit::<_, _, true>(backend, planes, bounds, config, Some(probe));
    if !valid {
        probe.sample = None;
    }
    valid
}

/// Applies AV2 § 7.19 CCSO in place to rows `y_range.0..y_range.1`, columns `x_range.0..x_range.1`
/// of `planes.dst`, reading deblocked luma rows clamped to `luma_y_clamp` and columns clamped to
/// `tile_clamp`. Returns `false` if geometry or slice lengths are invalid.
#[inline(never)]
pub fn ccso_filter_unit_with<D: ReconSample, L: ReconSample>(
    backend: SimdBackend,
    planes: &mut CcsoUnitPlanes<'_, D, L>,
    y_range: (usize, usize),
    x_range: (usize, usize),
    luma_y_clamp: (usize, usize),
    tile_clamp: (usize, usize),
    sub_y: usize,
    bo_only: bool,
    config: &CcsoRowConfig,
) -> bool {
    let bounds = (y_range, x_range, luma_y_clamp, tile_clamp, sub_y, bo_only);
    filter_unit::<_, _, false>(backend, planes, bounds, config, None)
}

#[expect(
    clippy::inline_always,
    reason = "specialize the probe at the SIMD dispatch boundary"
)]
#[inline(always)]
fn filter_unit<D: ReconSample, L: ReconSample, const OBSERVE: bool>(
    backend: SimdBackend,
    planes: &mut CcsoUnitPlanes<'_, D, L>,
    bounds: CcsoUnitBounds,
    config: &CcsoRowConfig,
    probe: Option<&mut CcsoProbe>,
) -> bool {
    let (y_range, x_range, luma_y_clamp, tile_clamp, _, _) = bounds;
    let ((dst_w, dst_s, dst_oy), (luma_w, luma_s, _, _)) = (planes.dst_geom, planes.luma_geom);
    if y_range.0 > y_range.1
        || x_range.0 > x_range.1
        || x_range.1 > dst_w
        || y_range.0 < dst_oy
        || luma_y_clamp.0 > luma_y_clamp.1
        || tile_clamp.0 > tile_clamp.1
        || luma_s < luma_w
        || dst_s < dst_w
        || !(1..=5).contains(&config.lut_blocks)
    {
        return false;
    }
    if y_range.0 == y_range.1 || x_range.0 == x_range.1 {
        return true;
    }
    if tile_clamp.1 >= luma_w {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    if !OBSERVE
        && let Some(v4) = backend.avx512_v4()
        && config.sub_x <= 1
    {
        let (sub_x, (min, max), sub_y, bo_only) = (config.sub_x, tile_clamp, bounds.4, bounds.5);
        let radius = if bo_only {
            0
        } else {
            config.sample_offsets[0]
                .0
                .unsigned_abs()
                .max(config.sample_offsets[1].0.unsigned_abs())
        };
        let safe_start = (min + radius).div_ceil(1 << sub_x);
        let first = if x_range.0 < safe_start {
            (x_range.0 + GROUP).max(safe_start).min(x_range.1)
        } else {
            x_range.0
        };
        let last = x_range
            .1
            .min((max + 1).min(luma_w).saturating_sub(radius) >> sub_x);
        let end = first + (last.saturating_sub(first) / GROUP) * GROUP;
        if end > first {
            let mut v4_end = first;
            if let (Some(dst16), Some(luma16)) =
                (D::u16_slice_mut(planes.dst), L::u16_slice(planes.luma))
            {
                if !crate::avx512_v4::ccso_unit_u16(
                    v4,
                    dst16,
                    planes.dst_geom,
                    luma16,
                    planes.luma_geom,
                    y_range,
                    (first, end),
                    luma_y_clamp,
                    sub_y,
                    bo_only,
                    config,
                ) {
                    return false;
                }
                v4_end = end;
            }
            if v4_end > first {
                let left_ok = first == x_range.0
                    || filter_unit::<D, L, false>(
                        backend.without_avx512(),
                        planes,
                        (
                            y_range,
                            (x_range.0, first),
                            luma_y_clamp,
                            tile_clamp,
                            sub_y,
                            bo_only,
                        ),
                        config,
                        None,
                    );
                let right_ok = v4_end == x_range.1
                    || filter_unit::<D, L, false>(
                        backend.without_avx512(),
                        planes,
                        (
                            y_range,
                            (v4_end, x_range.1),
                            luma_y_clamp,
                            tile_clamp,
                            sub_y,
                            bo_only,
                        ),
                        config,
                        None,
                    );
                return left_ok && right_ok;
            }
        }
    }
    splot_core::with_simd!(backend, simd => match config.sub_x {
        0 => ccso_unit_lanes::<_, D, L, 0, 32, OBSERVE, true>(simd, planes, bounds, config, probe),
        1 => ccso_unit_lanes::<_, D, L, 1, 64, OBSERVE, true>(simd, planes, bounds, config, probe),
        _ => None,
    })
    .is_some()
}

/// Columns a tap may start left of the tile, and spare columns to the right.
const TAP_MARGIN: usize = 8;
const STAGED: usize = 4 * GROUP + 2 * TAP_MARGIN;

/// Borrows a complete luma span or replicates the nearest sample at each tile edge.
#[inline(always)]
fn ccso_taps<'a, L: ReconSample, const W: usize>(
    row: &'a [L],
    start: isize,
    (min, max): (usize, usize),
    staged: &'a mut [L; STAGED],
) -> Option<&'a [L; W]> {
    const { assert!(W <= 2 * GROUP) };
    let tile = row.get(min..=max)?;
    let at = (start - min as isize).min(tile.len() as isize);
    if let Some(inside) = usize::try_from(at)
        .ok()
        .and_then(|at| tile.get(at..)?.first_chunk())
    {
        return Some(inside);
    }
    let from = tile.len().saturating_sub(W).min(at.max(0) as usize);
    let (left, right) = staged.split_at_mut(TAP_MARGIN);
    left.fill(*tile.first()?);
    right[..2 * W + TAP_MARGIN].fill(*tile.last()?);
    if let Some(window) = tile[from..].first_chunk::<W>() {
        right[..W].copy_from_slice(window); // splot-copy-ok: one clipped CCSO group
    } else {
        right[..tile.len()].copy_from_slice(tile); // splot-copy-ok: one clipped CCSO group
    }
    let shift = usize::try_from(at - from as isize + TAP_MARGIN as isize).ok()?;
    staged.get(shift..)?.first_chunk()
}

#[inline(always)]
fn ccso_luma<S: Simd, V: SimdBase<S>, const SUB_X: usize>(
    simd: S,
    row: &[V::Element],
) -> Option<V> {
    let low = V::from_slice(simd, row.get(..V::LEN)?);
    if SUB_X == 0 {
        return Some(low);
    }
    Some(low.unzip_low(V::from_slice(simd, row.get(V::LEN..2 * V::LEN)?)))
}

#[inline(always)]
fn ccso_unit_lanes<
    S: Simd,
    D: ReconSample,
    L: ReconSample,
    const SUB_X: usize,
    const WIDE_LUMA: usize,
    const OBSERVE: bool,
    const NATIVE_NEON: bool,
>(
    simd: S,
    planes: &mut CcsoUnitPlanes<'_, D, L>,
    ((y_start, y_end), (x_start, x_end), (min_ly, max_ly), tile_clamp, sub_y, bo_only): CcsoUnitBounds,
    config: &CcsoRowConfig,
    mut probe: Option<&mut CcsoProbe>,
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let ((dst_w, dst_s, dst_oy), (luma_w, luma_s, luma_oy, luma_rows)) =
            (planes.dst_geom, planes.luma_geom);
        let has_edges = !bo_only;
        let ([dx0, dx1], [dy0, dy1]) = if has_edges {
            let [(x0, y0), (x1, y1)] = config.sample_offsets;
            ([x0, x1], [y0, y1])
        } else {
            ([0; 2], [0; 2])
        };
        let step = CCSO_LANES << SUB_X;
        let blocks = config.lut_blocks;
        let (cw0, cw1) = (config.max_edge_interval * config.max_band, config.max_band);
        let (w0_16, w1_16) = (
            u16x16::splat(simd, cw0 as u16),
            u16x16::splat(simd, cw1 as u16),
        );
        let (w0_8, w1_8) = (u8x32::splat(simd, cw0 as u8), u8x32::splat(simd, cw1 as u8));
        let (zero_16, zero_8) = (u16x16::splat(simd, 0), u8x32::splat(simd, 0));
        macro_rules! edge_offset {
            ($r0:expr, $r1:expr, $c:expr, $q:expr, $w0:expr, $w1:expr, $z:expr) => {{
                let (r0, r1, c, q) = ($r0, $r1, $c, $q);
                let mut o = r0.saturating_add(q).simd_ge(c).select($w0, $z)
                    + r1.saturating_add(q).simd_ge(c).select($w1, $z);
                if !config.edge_clf {
                    let t = c.saturating_add(q);
                    o += r0.simd_gt(t).select($w0, $z) + r1.simd_gt(t).select($w1, $z);
                }
                o
            }};
        }
        let q16 = u16x16::splat(simd, config.quant_step as u16);
        let index_u16 = {
            #[inline(always)]
            |rows: [&[L]; 3]| -> Option<u8x16<S>> {
                let load = {
                    #[inline(always)]
                    |row| ccso_luma::<S, u16x16<S>, SUB_X>(simd, L::u16_slice(row)?)
                };
                let c = load(rows[0])?;
                let mut idx = c >> u32::from(config.band_shift);
                if has_edges {
                    idx += edge_offset!(
                        load(rows[1])?,
                        load(rows[2])?,
                        c,
                        q16,
                        w0_16,
                        w1_16,
                        zero_16
                    );
                }
                let (lo, hi) = simd.split_u16x16(idx);
                Some(simd.narrow_u16x8(lo, hi))
            }
        };
        let (max_s, zero_i16) = (
            i16x16::splat(simd, config.max_sample as i16),
            i16x16::splat(simd, 0),
        );
        let q8 = u8x32::splat(simd, config.quant_step.clamp(0, 255) as u8);
        let bshift = u32::from(config.band_shift.min(8));
        let (bmask, bias) = (
            u8x32::splat(simd, (0xffu16 >> bshift) as u8),
            u8x32::splat(simd, 0x80),
        );
        let luma8 = {
            #[inline(always)]
            |row: &[L]| ccso_luma::<S, u8x32<S>, SUB_X>(simd, L::u8_slice(row)?)
        };
        let wide_index = {
            #[inline(always)]
            |c: &[L], t0: &[L], t1: &[L]| -> Option<u8x32<S>> {
                if L::u8_slice(c).is_none() {
                    let half = {
                        #[inline(always)]
                        |at| index_u16([c.get(at..)?, t0.get(at..)?, t1.get(at..)?])
                    };
                    return Some(simd.combine_u8x16(half(0)?, half(step)?));
                }
                let cv = luma8(c)?;
                let mut idx = {
                    #[cfg(target_arch = "aarch64")]
                    if NATIVE_NEON && let Some(tok) = simd.level().as_neon() {
                        let shifted = neon::band_shift_u8_32(
                            tok,
                            u8x32::from_slice(tok, cv.as_slice()),
                            bshift,
                        );
                        u8x32::from_slice(simd, shifted.as_slice())
                    } else {
                        (cv.bitcast::<u16x16<S>>() >> bshift).bitcast::<u8x32<S>>() & bmask
                    }
                    #[cfg(not(target_arch = "aarch64"))]
                    {
                        (cv.bitcast::<u16x16<S>>() >> bshift).bitcast::<u8x32<S>>() & bmask
                    }
                };
                if has_edges {
                    idx += edge_offset!(luma8(t0)?, luma8(t1)?, cv, q8, w0_8, w1_8, zero_8);
                }
                Some(idx)
            }
        };
        let add = {
            #[inline(always)]
            |offset: u8x32<S>, output: &mut [D; GROUP]| {
                if let Some(bytes) = D::u8_slice_mut(output) {
                    #[cfg(target_arch = "aarch64")]
                    if NATIVE_NEON && let Some(tok) = simd.level().as_neon() {
                        let dst = u8x32::from_slice(tok, bytes);
                        let off = u8x32::from_slice(tok, offset.as_slice());
                        neon::add_u8_32(tok, dst, off).store_slice(bytes);
                        return Some(());
                    }
                    let offset = offset.bitcast::<i8x32<S>>();
                    let s = (u8x32::from_slice(simd, bytes) ^ bias).bitcast::<i8x32<S>>();
                    (s.saturating_add(offset).bitcast::<u8x32<S>>() ^ bias).store_slice(bytes);
                    return Some(());
                }
                let offset = offset.bitcast::<i8x32<S>>();
                let (lo, hi) = simd.widen_i8x32(offset);
                for (out, off) in D::u16_slice_mut(output)?
                    .as_chunks_mut::<CCSO_LANES>()
                    .0
                    .iter_mut()
                    .zip([lo, hi])
                {
                    let v = (u16x16::from_slice(simd, out).bitcast::<i16x16<S>>() + off)
                        .max(zero_i16)
                        .min(max_s);
                    v.bitcast::<u16x16<S>>().store_slice(out);
                }
                Some(())
            }
        };
        #[cfg(target_arch = "aarch64")]
        let neon_lut = if NATIVE_NEON {
            simd.level()
                .as_neon()
                .map(|tok| (tok, neon::load_lut(tok, &config.offset_lut, blocks)))
        } else {
            None
        };
        let [t0, t1, t2, t3, t4]: [u8x32<S>; 5] = core::array::from_fn(|b| {
            let at = b.min(blocks - 1) * 16;
            let t = u8x16::from_slice(simd, &config.offset_lut[at..at + 16]);
            simd.combine_u8x16(t, t)
        });
        let lookup = {
            #[inline(always)]
            |index: u8x32<S>| {
                #[cfg(target_arch = "aarch64")]
                if let Some((tok, lut)) = neon_lut {
                    let res = neon::lookup32(tok, lut, u8x32::from_slice(tok, index.as_slice()));
                    return u8x32::from_slice(simd, res.as_slice());
                }
                let low = index & 15;
                let mut o = t0.swizzle_dyn_within_blocks(low);
                macro_rules! step {
                    ($n:expr, $t:expr, $c:expr) => {
                        if blocks > $n {
                            o = index
                                .simd_gt($c)
                                .select($t.swizzle_dyn_within_blocks(low), o);
                        }
                    };
                }
                step!(1, t1, 15);
                step!(2, t2, 31);
                step!(3, t3, 47);
                step!(4, t4, 63);
                o
            }
        };

        let (min, max) = tile_clamp;
        let mut observe = |x: usize,
                           y: usize,
                           rows: [&[L]; 3],
                           output: &[D],
                           index: u8x32<S>,
                           offset: u8x32<S>| {
            if let Some(p) = probe.as_deref_mut()
                && p.y == y
                && p.x >= x
                && p.x - x < output.len()
            {
                let lane = p.x - x;
                let read = |row: &[L], dx: isize, dy: isize| CcsoLuma {
                    x: (p.x << SUB_X).saturating_add_signed(dx).clamp(min, max),
                    y: (p.y << sub_y)
                        .saturating_add_signed(dy)
                        .clamp(min_ly, max_ly),
                    value: row[lane << SUB_X].to_u16(),
                };
                let indices: [u8; GROUP] = index.into();
                let offsets: [u8; GROUP] = offset.into();
                p.sample = Some(CcsoSample {
                    input: output[lane].to_u16(),
                    center: read(rows[0], 0, 0),
                    taps: has_edges.then(|| [read(rows[1], dx0, dy0), read(rows[2], dx1, dy1)]),
                    band_shift: config.band_shift,
                    bands: config.max_band,
                    intervals: config.max_edge_interval,
                    quant_step: config.quant_step,
                    index: indices[lane],
                    offset: offsets[lane] as i8,
                });
            }
        };
        let radius = dx0.unsigned_abs().max(dx1.unsigned_abs());
        let safe_start = (min + radius).div_ceil(1 << SUB_X);
        let first = if x_start < safe_start {
            (x_start + GROUP).max(safe_start).min(x_end)
        } else {
            x_start
        };
        let last = x_end.min((max + 1).min(luma_w).saturating_sub(radius) >> SUB_X);
        let end = first + (last.saturating_sub(first) / GROUP) * GROUP;
        let groups = (end - first) / GROUP;
        let luma_span = groups * WIDE_LUMA;
        let (c_x0, t0_x0, t1_x0) = if groups > 0 {
            let b = first << SUB_X;
            (b, b.checked_add_signed(dx0)?, b.checked_add_signed(dx1)?)
        } else {
            (0, 0, 0)
        };
        let luma_row = {
            #[inline(always)]
            |yl: isize| -> Option<&[L]> {
                let local =
                    (yl.clamp(min_ly as isize, max_ly as isize) as usize).checked_sub(luma_oy)?;
                let off = (local < luma_rows).then(|| local.checked_mul(luma_s))??;
                planes.luma.get(off..off + luma_w)
            }
        };
        let luma_rows_at = {
            #[inline(always)]
            |y3: usize| -> Option<([&[L]; 3], usize)> {
                let yl = (y3 << sub_y) as isize;
                let c = luma_row(yl)?;
                let (r0, r1) = if has_edges {
                    (luma_row(yl + dy0)?, luma_row(yl + dy1)?)
                } else {
                    (c, c)
                };
                Some(([c, r0, r1], (y3 - dst_oy).checked_mul(dst_s)?))
            }
        };
        let [a, b, c] = &mut [[L::default(); STAGED]; 3];
        for y3 in y_start..y_end {
            let ([center_row, row0, row1], dst_off) = luma_rows_at(y3)?;
            if groups > 0 {
                let c_in = center_row
                    .get(c_x0..c_x0 + luma_span)?
                    .as_chunks::<WIDE_LUMA>()
                    .0;
                let r0_in = row0
                    .get(t0_x0..t0_x0 + luma_span)?
                    .as_chunks::<WIDE_LUMA>()
                    .0;
                let r1_in = row1
                    .get(t1_x0..t1_x0 + luma_span)?
                    .as_chunks::<WIDE_LUMA>()
                    .0;
                let dst_in = planes
                    .dst
                    .get_mut(dst_off + first..dst_off + end)?
                    .as_chunks_mut::<GROUP>()
                    .0;
                for g in 0..groups {
                    let index = wide_index(&c_in[g], &r0_in[g], &r1_in[g])?;
                    let offset = lookup(index);
                    if OBSERVE {
                        observe(
                            first + g * GROUP,
                            y3,
                            [&c_in[g], &r0_in[g], &r1_in[g]],
                            &dst_in[g],
                            index,
                            offset,
                        );
                    }
                    add(offset, &mut dst_in[g])?;
                }
            }
            if first != x_start || end != x_end {
                let destination = planes.dst.get_mut(dst_off..dst_off + dst_w)?;
                for (start, stop) in [(x_start, first), (end, x_end)] {
                    for (i, samples) in destination
                        .get_mut(start..stop)?
                        .chunks_mut(GROUP)
                        .enumerate()
                    {
                        let at = ((start + i * GROUP) << SUB_X) as isize;
                        let center = ccso_taps::<L, WIDE_LUMA>(center_row, at, tile_clamp, a)?;
                        let tap0 = ccso_taps::<L, WIDE_LUMA>(row0, at + dx0, tile_clamp, b)?;
                        let tap1 = ccso_taps::<L, WIDE_LUMA>(row1, at + dx1, tile_clamp, c)?;
                        let index = wide_index(center, tap0, tap1)?;
                        let offset = lookup(index);
                        if OBSERVE {
                            observe(
                                start + i * GROUP,
                                y3,
                                [center, tap0, tap1],
                                samples,
                                index,
                                offset,
                            );
                        }
                        if let Some(output) = samples.first_chunk_mut::<GROUP>() {
                            add(offset, output)?;
                        } else {
                            let mut group = [D::default(); GROUP];
                            group[..samples.len()].copy_from_slice(samples); // splot-copy-ok: one partial CCSO group
                            add(offset, &mut group)?;
                            samples.copy_from_slice(&group[..samples.len()]); // splot-copy-ok: one partial CCSO group
                        }
                    }
                }
            }
        }
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_row(
        dst: &mut [u16],
        center: &[u16],
        taps: Option<(&[u16], &[u16])>,
        (x_start, x_end): (usize, usize),
        (min_x, max_x): (usize, usize),
        cfg: &CcsoRowConfig,
    ) {
        let score = |diff: i32| {
            if diff > cfg.quant_step && !cfg.edge_clf {
                2
            } else {
                usize::from(diff >= -cfg.quant_step)
            }
        };
        let clamp = |pos: isize| pos.clamp(min_x as isize, max_x as isize) as usize;
        for (col, out) in dst.iter_mut().enumerate().take(x_end).skip(x_start) {
            let xl = (col << cfg.sub_x) as isize;
            let ctr = i32::from(center[clamp(xl)]);
            let band = (ctr as usize) >> cfg.band_shift;
            let idx = taps.map_or(band, |(r0, r1)| {
                let s0 = score(i32::from(r0[clamp(xl + cfg.sample_offsets[0].0)]) - ctr);
                let s1 = score(i32::from(r1[clamp(xl + cfg.sample_offsets[1].0)]) - ctr);
                (s0 * cfg.max_edge_interval + s1) * cfg.max_band + band
            });
            *out = (i32::from(*out) + i32::from(cfg.offset_lut[idx] as i8)).clamp(0, cfg.max_sample)
                as u16;
        }
    }

    #[test]
    fn observed_lanes_match_scalar_filter_and_clear_on_failure() {
        let luma: Vec<u16> = (0..130).map(|i| (i * 43) % 1024).collect();
        let mut lut = [0; CCSO_LUT_LEN];
        for (i, entry) in lut.iter_mut().enumerate() {
            *entry = (i as i8 - 30) as u8;
        }
        for intervals in [1, 2, 3] {
            let cfg = CcsoRowConfig {
                sub_x: 1,
                edge_clf: intervals == 2,
                quant_step: 16,
                max_edge_interval: intervals,
                max_band: 8,
                sample_offsets: [(-1, 0), (1, 0)],
                max_sample: 1023,
                band_shift: 7,
                offset_lut: lut,
                lut_blocks: (8 * intervals * intervals).div_ceil(16),
            };
            let mut expected = [10; 65];
            scalar_row(
                &mut expected,
                &luma,
                (intervals > 1).then_some((&luma[..], &luma[..])),
                (0, 65),
                (0, 129),
                &cfg,
            );
            for x in [0, 31, 32, 63, 64, 65] {
                let mut probe = CcsoProbe::new(x, 0);
                let mut output = [10u16; 65];
                let mut run = |probe: &mut CcsoProbe, clamp| {
                    ccso_filter_unit_observed_with(
                        crate::test_backend(),
                        &mut CcsoUnitPlanes {
                            dst: &mut output,
                            dst_geom: (65, 65, 0),
                            luma: &luma,
                            luma_geom: (130, 130, 0, 1),
                        },
                        (0, 1),
                        (0, 65),
                        (0, 0),
                        clamp,
                        0,
                        intervals == 1,
                        &cfg,
                        Some(probe),
                    )
                };
                assert!(run(&mut probe, (0, 129)));
                if x < 65 {
                    let sample = probe.sample().unwrap();
                    assert_eq!(
                        sample.center,
                        CcsoLuma {
                            x: x * 2,
                            y: 0,
                            value: luma[x * 2]
                        }
                    );
                    assert_eq!(sample.input, 10);
                    assert_eq!(sample.taps.is_some(), intervals > 1);
                    if intervals == 1 {
                        assert_eq!(u16::from(sample.index), luma[x * 2] >> 7);
                    }
                    assert_eq!(sample.offset, lut[usize::from(sample.index)] as i8);
                    assert_eq!(
                        i32::from(expected[x]),
                        (10 + i32::from(sample.offset)).max(0)
                    );
                } else {
                    assert!(probe.sample().is_none());
                }
                assert!(!run(&mut probe, (0, 130)));
                assert!(probe.sample().is_none());
                assert_eq!(output, expected);
            }
        }
    }

    #[test]
    fn ccso_simd_matches_scalar_oracle_across_lane_boundaries() {
        let mut seed = 0x51a7_c0de_u64;
        let offsets = [
            [(0, -1), (0, 1)],
            [(-1, 0), (1, 0)],
            [(-2, -1), (2, 1)],
            [(2, 0), (-2, 0)],
        ];
        for (bits, max_s) in [(8u8, 255u16), (10, 1023)] {
            for sub_x in [0usize, 1] {
                for (bo_only, edge_clf, band_log2, max_edge) in [
                    (true, false, 4u8, 1usize),
                    (false, true, 3, 2),
                    (false, false, 3, 3),
                ] {
                    let max_band = 1usize << band_log2;
                    let total = max_edge * max_edge * max_band;
                    let mut lut = [0u8; CCSO_LUT_LEN];
                    for entry in &mut lut[..total] {
                        let pick = crate::lcg_next(&mut seed) as usize % CCSO_OFFSET.len();
                        *entry = (CCSO_OFFSET[pick] * 3) as i8 as u8;
                    }
                    if lut[..total].iter().all(|&byte| byte == 0) {
                        lut[0] = 3;
                    }
                    for &sample_offsets in &offsets {
                        let cfg = CcsoRowConfig {
                            sub_x,
                            edge_clf,
                            quant_step: 16,
                            max_edge_interval: max_edge,
                            max_band,
                            sample_offsets,
                            max_sample: i32::from(max_s),
                            band_shift: bits - band_log2,
                            offset_lut: lut,
                            lut_blocks: total.div_ceil(16),
                        };
                        for width in [1usize, 3, 15, 16, 17, 31, 32, 33, 49, 64, 65, 128] {
                            let (luma_w, rows, luma_rows) = ((width << sub_x) + 4, 2usize, 4usize);
                            let (clamp, y_clamp) = ((0, luma_w - 1), (0, luma_rows - 1));
                            let spans = [
                                ((0, width), clamp),
                                ((1, width), clamp),
                                ((1, width), (2, 2 + luma_w / 3)),
                                ((1, width), (2, luma_w * 2 / 3)),
                            ];
                            for pat in 0..4u32 {
                                let mut make = |len: usize| -> Vec<u16> {
                                    (0..len)
                                        .map(|idx| match pat {
                                            0 => 0,
                                            1 => max_s,
                                            2 => [0, max_s][idx & 1],
                                            _ => {
                                                (crate::lcg_next(&mut seed)
                                                    % (u64::from(max_s) + 1))
                                                    as u16
                                            }
                                        })
                                        .collect()
                                };
                                let (luma, mut base) =
                                    (make(luma_rows * luma_w), make(rows * width));
                                if width == 1 && pat == 3 {
                                    base[0] = max_s / 2;
                                }
                                for (span, clamp) in spans {
                                    let mut want = base.clone();
                                    for row_idx in 0..rows {
                                        let yl = (row_idx + 1) as isize;
                                        let row = |ry: isize| {
                                            let clamped = ry.clamp(0, y_clamp.1 as isize) as usize;
                                            &luma[clamped * luma_w..(clamped + 1) * luma_w]
                                        };
                                        let taps = (!bo_only).then(|| {
                                            (
                                                row(yl + sample_offsets[0].1),
                                                row(yl + sample_offsets[1].1),
                                            )
                                        });
                                        scalar_row(
                                            &mut want[row_idx * width..(row_idx + 1) * width],
                                            row(yl),
                                            taps,
                                            span,
                                            clamp,
                                            &cfg,
                                        );
                                    }
                                    for backend in
                                        crate::wide_kernels::test_support::host_backends()
                                    {
                                        macro_rules! call {
                                            ($dst:expr, $luma:expr, $lw:expr, $tc:expr, $bo:expr) => {
                                                ccso_filter_unit_with(
                                                    backend,
                                                    &mut CcsoUnitPlanes {
                                                        dst: $dst,
                                                        dst_geom: (width, width, 1),
                                                        luma: $luma,
                                                        luma_geom: ($lw, $lw, 0, luma_rows),
                                                    },
                                                    (1, 1 + rows),
                                                    span,
                                                    y_clamp,
                                                    $tc,
                                                    0,
                                                    $bo,
                                                    &cfg,
                                                )
                                            };
                                        }
                                        let mut got16 = base.clone();
                                        assert!(call!(&mut got16, &luma, luma_w, clamp, bo_only));
                                        assert_eq!(got16, want);
                                        if span.0 == 0
                                            && (width == 1 || (width == 32 && sub_x == 0))
                                            && bo_only
                                            && pat == 0
                                        {
                                            let lw = if width == 32 { 32 } else { luma_w };
                                            for (bad, ok) in [
                                                ((1, 0), false),
                                                ((0, lw), false),
                                                ((0, lw - 1), true),
                                            ] {
                                                assert_eq!(
                                                    call!(
                                                        &mut base.clone(),
                                                        &luma[..luma_rows * lw],
                                                        lw,
                                                        bad,
                                                        true
                                                    ),
                                                    ok
                                                );
                                            }
                                        }
                                        if bits == 8 {
                                            let l8: Vec<u8> =
                                                luma.iter().map(|&val| val as u8).collect();
                                            let mut got8: Vec<u8> =
                                                base.iter().map(|&val| val as u8).collect();
                                            assert!(call!(&mut got8, &l8, luma_w, clamp, bo_only));
                                            assert!(
                                                got8.iter()
                                                    .map(|&val| u16::from(val))
                                                    .eq(want.iter().copied())
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_ccso() {
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
        fn run_depth<T: ReconSample>(
            policy: splot_core::simd::SimdPolicy,
            resolved: SimdBackend,
            backend: SimdBackend,
            isa: &'static str,
            bits: u8,
            sub_x: usize,
        ) {
            let (w, h, max_s) = (128usize, 64usize, (1u16 << bits) - 1);
            let (lw, lh) = ((w << sub_x) + 4, h + 4);
            let mut seed = 0x51a7_c0de_u64;
            let mut lut = [0u8; CCSO_LUT_LEN];
            for (i, e) in lut.iter_mut().enumerate().take(72) {
                *e = (CCSO_OFFSET[i % CCSO_OFFSET.len()] * 3) as i8 as u8;
            }
            let cfg = CcsoRowConfig {
                sub_x,
                edge_clf: false,
                quant_step: 16,
                max_edge_interval: 3,
                max_band: 8,
                sample_offsets: [(-1, -1), (1, 1)],
                max_sample: i32::from(max_s),
                band_shift: bits - 3,
                offset_lut: lut,
                lut_blocks: 5,
            };
            let luma: Vec<T> = (0..lw * lh)
                .map(|_| {
                    T::try_from_u16((crate::lcg_next(&mut seed) % (u64::from(max_s) + 1)) as u16)
                        .unwrap()
                })
                .collect();
            let base: Vec<T> = (0..w * h)
                .map(|_| {
                    T::try_from_u16((crate::lcg_next(&mut seed) % (u64::from(max_s) + 1)) as u16)
                        .unwrap()
                })
                .collect();
            let fp = fingerprint(luma.iter().take(256).flat_map(|v| v.to_u16().to_le_bytes()));
            let wl = format!("recon/ccso/{bits}bit/subx{sub_x}/128x64");
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{bits},"sub_x":{sub_x},"width":{w},"height":{h},"lut_blocks":5}}"#
            );
            let bounds = ((0, h), (0, w), (0, lh - 1), (0, lw - 1), 0, false);
            let run = |label: &str, src: KernelSource, native: bool| {
                let mut out = base.clone();
                let fix = Fixture {
                    workload_id: &wl,
                    descriptor: &desc,
                    input_fingerprint: fp,
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    implementation: &format!("ccso.{label}.{isa}"),
                    source: src,
                    production_dispatch: false,
                };
                checked_case(
                    &format!("{wl}/{label}"),
                    &fix,
                    &mut out,
                    |dst| {
                        let mut planes = CcsoUnitPlanes {
                            dst,
                            dst_geom: (w, w, 0),
                            luma: &luma,
                            luma_geom: (lw, lw, 0, lh),
                        };
                        splot_core::with_simd!(backend, simd => match (sub_x, native) {
                            (0, false) => ccso_unit_lanes::<_, T, T, 0, 32, false, false>(simd, &mut planes, bounds, &cfg, None),
                            (0, true) => ccso_unit_lanes::<_, T, T, 0, 32, false, true>(simd, &mut planes, bounds, &cfg, None),
                            (1, false) => ccso_unit_lanes::<_, T, T, 1, 64, false, false>(simd, &mut planes, bounds, &cfg, None),
                            _ => ccso_unit_lanes::<_, T, T, 1, 64, false, true>(simd, &mut planes, bounds, &cfg, None),
                        }).is_some()
                    },
                    |_, ok| assert!(ok),
                );
            };
            run("generic", KernelSource::generic(isa), false);
            #[cfg(target_arch = "aarch64")]
            run("neon", KernelSource::NativeSimd("neon"), true);
        }
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.without_avx512();
        let isa = backend.kind().as_str();
        for sub_x in [0, 1] {
            run_depth::<u8>(policy, resolved, backend, isa, 8, sub_x);
            run_depth::<u16>(policy, resolved, backend, isa, 10, sub_x);
        }
    }
}
