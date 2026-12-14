// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.5 guided detail filter (GDF) SIMD kernels and column-tile runner.

use fearless_simd::{
    Simd, SimdIntWiden, i8x16, i8x32, i16x8, i16x16, i32x8, mask16x8, prelude::*, u8x16, u8x32,
    u16x8, u16x16,
};
use splot_core::simd::SimdBackend;
use splot_core::tables::loop_restoration::{
    GDF_ALPHA, GDF_BIAS, GDF_INTER_ERROR, GDF_INTRA_ERROR, GDF_WEIGHT,
};

use crate::math::round2_signed_i32;
use crate::{BitDepth, LoopRestorationPlaneBounds, LoopRestorationSource, ReconSample};

#[cfg(target_arch = "x86_64")]
#[path = "gdf_filter/inlane.rs"]
mod inlane;

/// Vertical and horizontal sample reach read around a GDF block.
pub const GDF_READ_RADIUS: usize = 7;

/// Reference-distance table index used by intra frames.
pub const GDF_INTRA_REF_DST: usize = 0;

const TAP_REACH: usize = GDF_READ_RADIUS - 1;
const WINDOW_ROWS: usize = 2 * TAP_REACH + 2;
const TILE_COLS: usize = 256;
const TILE_STRIDE: usize = TILE_COLS + 32;
const TILE_SPAN: usize = (WINDOW_ROWS - 1) * TILE_STRIDE + 28;
const _: () =
    assert!(TILE_STRIDE >= TILE_COLS + 2 * GDF_READ_RADIUS && TILE_COLS.is_multiple_of(16));

#[rustfmt::skip]
const GDF_COORDS: [(isize, isize); 18] = [
    (6, 0), (5, 0), (4, 0), (3, 0), (2, 1), (2, 0), (2, -1), (1, 2), (1, 1),
    (1, 0), (1, -1), (1, -2), (0, 6), (0, 5), (0, 4), (0, 3), (0, 2), (0, 1),
];

/// Parameters of one contiguous horizontal GDF run within a stripe.
#[derive(Clone, Copy, Debug)]
pub struct GdfRunConfig {
    /// First luma column of the run.
    pub x: usize,
    /// First luma row of the stripe.
    pub y: usize,
    /// Width of the run in luma samples (even).
    pub width: usize,
    /// Height of the stripe in luma samples (even).
    pub height: usize,
    /// Total frame luma width.
    pub frame_width: usize,
    /// Output stripe row stride in samples.
    pub base_stride: usize,
    /// Stream bit depth.
    pub bit_depth: BitDepth,
    /// Quantizer-table index (`0..6`).
    pub qp_idx: usize,
    /// Reference-distance table index (`0` for intra, `1..=5` for inter).
    pub ref_dst_idx: usize,
    /// `GdfPixScale` multiplier (`1..=4`, or `1 << (12 - bit_depth)` for exact error extraction).
    pub pix_scale: i32,
    /// Output sample clamp ceiling.
    pub max_sample: i32,
}

type RunParamsKey = (usize, usize, i32, BitDepth);
type GradChunk = [[u16; 16]; 4];

#[derive(Default)]
struct ClassScratch {
    grads: Vec<GradChunk>,
    errors: Vec<i8>,
    table: Vec<i8>,
    table_key: Option<RunParamsKey>,
    classes: [[i32; 8]; TILE_COLS / 16],
}

/// Reusable worker-local scratch for [`gdf_filter_run_with`].
#[derive(Default)]
pub struct GdfTileScratch {
    source: Vec<u16>,
    class_scratch: ClassScratch,
    run_params: Option<(RunParamsKey, Box<RunParams>)>,
}

enum GdfRowSource<'a, T> {
    RepeatPrev,
    InRun(usize),
    External(&'a [T]),
}

enum GdfTileRows<'a, T> {
    Fast {
        fringes: &'a [GdfRowSource<'a, T>; 2 * TAP_REACH],
        separate_cdef: Option<(&'a [T], usize)>,
    },
    Full(&'a [GdfRowSource<'a, T>]),
}

/// Filters one contiguous horizontal GDF run over `output` (rows `run.y..run.y + run.height`,
/// stride `run.base_stride`). When `separate_cdef` is `Some((samples, stride))`, post-CDEF/CCSO
/// rows inside `run.y..run.y + run.height` are read from it; otherwise they are read directly
/// from `output` one 256-column tile ahead of in-place writes. `external_row` supplies deblocked
/// (`CurrFrame`) rows and any `CdefFrame` rows outside `run.y..run.y + run.height`.
#[inline]
pub fn gdf_filter_run_with<'a, T: ReconSample>(
    backend: SimdBackend,
    bounds: &LoopRestorationPlaneBounds,
    run: &GdfRunConfig,
    separate_cdef: Option<(&'a [T], usize)>,
    output: &mut [T],
    scratch: &mut GdfTileScratch,
    external_row: impl Fn(LoopRestorationSource, usize) -> Option<&'a [T]>,
) -> bool {
    (|| -> Option<()> {
        const SIMD_ALIGN: usize = 32;
        const ALIGN_PADDING: usize = SIMD_ALIGN / size_of::<u16>() - 1;
        const _: () = assert!((TILE_STRIDE * size_of::<u16>()).is_multiple_of(SIMD_ALIGN));
        let rows = run.height.checked_add(2 * TAP_REACH)?;
        let area = rows.checked_mul(TILE_STRIDE)?;
        let y0_i = isize::try_from(run.y).ok()?;
        let (left, right) = (
            bounds.sample(isize::MIN, y0_i).x,
            bounds.sample(isize::MAX, y0_i).x,
        );
        if right >= run.frame_width || run.x.checked_add(run.width)? > run.base_stride {
            return None;
        }
        let (origin_y, end_y) = (y0_i - TAP_REACH as isize, run.y + run.height);
        let resolve = |y: isize, p: &mut Option<(LoopRestorationSource, usize)>| {
            let at = bounds.sample(left as isize, y);
            if *p == Some((at.source, at.y)) {
                return Some(GdfRowSource::RepeatPrev);
            }
            *p = Some((at.source, at.y));
            if at.source == LoopRestorationSource::CdefFrame && (run.y..end_y).contains(&at.y) {
                return Some(match separate_cdef {
                    Some((sep, s)) => {
                        let off = (at.y - run.y).checked_mul(s)?;
                        GdfRowSource::External(sep.get(off..off.checked_add(run.frame_width)?)?)
                    }
                    None => GdfRowSource::InRun((at.y - run.y).checked_mul(run.base_stride)?),
                });
            }
            Some(GdfRowSource::External(
                external_row(at.source, at.y).filter(|r| r.len() == run.frame_width)?,
            ))
        };
        let (a, b) = (
            bounds.sample(left as isize, y0_i),
            bounds.sample(left as isize, end_y.saturating_sub(1) as isize),
        );
        let mut fringes = [const { GdfRowSource::RepeatPrev }; 2 * TAP_REACH];
        let mut heap_sources = Vec::new();
        let mut prev = None;
        let tile_rows = if run.height > 0
            && (a.source, a.y) == (LoopRestorationSource::CdefFrame, run.y)
            && (b.source, b.y) == (LoopRestorationSource::CdefFrame, end_y - 1)
        {
            for (t, slot) in fringes[..TAP_REACH].iter_mut().enumerate() {
                *slot = resolve(origin_y + t as isize, &mut prev)?;
            }
            prev = Some((LoopRestorationSource::CdefFrame, end_y - 1));
            for (b, slot) in fringes[TAP_REACH..].iter_mut().enumerate() {
                *slot = resolve(end_y as isize + b as isize, &mut prev)?;
            }
            GdfTileRows::Fast {
                fringes: &fringes,
                separate_cdef,
            }
        } else {
            heap_sources.try_reserve_exact(rows).ok()?;
            for r in 0..rows {
                heap_sources.push(resolve(origin_y + r as isize, &mut prev)?);
            }
            GdfTileRows::Full(&heap_sources)
        };

        let tiles = run.width.div_ceil(TILE_COLS);
        let ahead = usize::from(separate_cdef.is_none());
        let (buffers, tile_w) = ((1 + ahead).min(tiles), TILE_COLS.min(run.width));
        let grads = 2 * ((tile_w >> 1).div_ceil(8) + 1);
        let errs = 2 * tile_w.next_multiple_of(16);
        if !grow_scratch(&mut scratch.source, buffers * area + ALIGN_PADDING)
            || !grow_scratch(&mut scratch.class_scratch.grads, grads)
            || !grow_scratch(&mut scratch.class_scratch.errors, errs)
        {
            return None;
        }
        let offset = scratch
            .source
            .as_ptr()
            .wrapping_add(TAP_REACH)
            .align_offset(SIMD_ALIGN);
        let source = scratch.source.get_mut(offset..)?;
        let key = (run.ref_dst_idx, run.qp_idx, run.pix_scale, run.bit_depth);
        let params = match &mut scratch.run_params {
            Some((k, p)) if *k == key => &**p,
            slot => &*slot.insert((key, Box::new(RunParams::new(run)))).1,
        };
        let cs = &mut scratch.class_scratch;
        let buffer = |i: usize| i % buffers * area..(i % buffers + 1) * area;
        for index in 0..tiles {
            let first = if index == 0 { 0 } else { index + ahead };
            for staged in first..=(index + ahead).min(tiles - 1) {
                let buf = source.get_mut(buffer(staged))?;
                fill_tile(backend, buf, staged, (left, right), run, &tile_rows, output)?;
            }
            let tile = GdfRunConfig {
                x: run.x + index * TILE_COLS,
                width: TILE_COLS.min(run.width - index * TILE_COLS),
                ..*run
            };
            let samples = source.get(buffer(index))?;
            if let Some(out) = T::u8_slice_mut(output) {
                filter_run(backend, samples, (&tile, params), out, cs)?;
            } else {
                filter_run(
                    backend,
                    samples,
                    (&tile, params),
                    T::u16_slice_mut(output)?,
                    cs,
                )?;
            }
        }
        Some(())
    })()
    .is_some()
}

#[inline]
fn grow_scratch<T: Clone + Default>(buffer: &mut Vec<T>, len: usize) -> bool {
    len <= buffer.len() || grow_scratch_cold(buffer, len)
}

#[cold]
#[inline(never)]
fn grow_scratch_cold<T: Clone + Default>(buffer: &mut Vec<T>, len: usize) -> bool {
    if buffer.try_reserve_exact(len - buffer.len()).is_ok() {
        buffer.resize(len, T::default());
        return true;
    }
    buffer.clear();
    false
}

#[inline(never)]
fn fill_tile<S: ReconSample>(
    backend: SimdBackend,
    samples: &mut [u16],
    tile: usize,
    (left, right): (usize, usize),
    block: &GdfRunConfig,
    tile_rows: &GdfTileRows<'_, S>,
    output: &[S],
) -> Option<()> {
    let skipped = tile.checked_mul(TILE_COLS)?;
    let cols = block.width.saturating_sub(skipped).min(TILE_COLS);
    let (height, width) = (
        block.height.checked_add(2 * TAP_REACH)?,
        cols + 2 * TAP_REACH,
    );
    let origin_x = isize::try_from(block.x + skipped).ok()? - TAP_REACH as isize;
    let pre = usize::try_from(left as isize - origin_x)
        .unwrap_or(0)
        .min(width);
    let post = usize::try_from(origin_x + width as isize - 1 - right as isize)
        .unwrap_or(0)
        .min(width - pre);
    let (mid, mid_start) = (
        width - pre - post,
        usize::try_from(origin_x + pre as isize).ok()?,
    );
    if cols == 0
        || mid == 0
        || right >= block.frame_width
        || TILE_STRIDE < width
        || samples.len() < (height - 1) * TILE_STRIDE + width
    {
        return None;
    }
    let shift = u32::from(10 - block.bit_depth.bits().min(10));
    splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        let copy_row = {
            #[inline(always)]
            |samples: &mut [u16], row: usize, src: &[S]| -> Option<()> {
                let start = row * TILE_STRIDE;
                let (pads, rest) = samples.get_mut(start..start + width)?.split_at_mut(pre);
                let (copied, posts) = rest.split_at_mut(mid);
                if let Some(bytes) = S::u8_slice(src) {
                    copy_shifted_with(simd, bytes, copied, shift);
                } else {
                    let words = S::u16_slice(src)?;
                    if shift == 0 {
                        copied.copy_from_slice(words); // splot-copy-ok: 10/12-bit GDF tile row needs no shift
                    } else {
                        copy_shifted_with(simd, words, copied, shift);
                    }
                }
                if pre > 0 {
                    pads.fill(copied[0]);
                }
                if post > 0 {
                    posts.fill(copied[mid - 1]);
                }
                Some(())
            }
        };
        let copy_src = {
            #[inline(always)]
            |samples: &mut [u16], row: usize, kind: &GdfRowSource<'_, S>| -> Option<()> {
                let start = row * TILE_STRIDE;
                let row_samples = match *kind {
                    GdfRowSource::RepeatPrev => {
                        samples.copy_within(start - TILE_STRIDE..start - TILE_STRIDE + width, start); // splot-copy-ok: repeat clamped vertical boundary row inside 256-col GDF tile scratch
                        return Some(());
                    }
                    GdfRowSource::External(slice) => slice,
                    GdfRowSource::InRun(off) => {
                        output.get(off..off.checked_add(block.frame_width)?)?
                    }
                };
                copy_row(samples, row, row_samples.get(mid_start..mid_start + mid)?)
            }
        };
        match *tile_rows {
            GdfTileRows::Fast {
                fringes,
                separate_cdef,
            } => {
                for (r, kind) in fringes[..TAP_REACH].iter().enumerate() {
                    copy_src(samples, r, kind)?;
                }
                let (buf, stride) = separate_cdef.unwrap_or((output, block.base_stride));
                if mid_start + mid > stride {
                    return None;
                }
                let need = (block.height - 1).checked_mul(stride)?.checked_add(mid_start + mid)?;
                let win = buf.get(mid_start..need)?;
                for r in 0..block.height {
                    copy_row(samples, TAP_REACH + r, &win[r * stride..r * stride + mid])?;
                }
                for (b, kind) in fringes[TAP_REACH..].iter().enumerate() {
                    copy_src(samples, TAP_REACH + block.height + b, kind)?;
                }
            }
            GdfTileRows::Full(row_sources) => {
                for (row, kind) in row_sources.iter().enumerate() {
                    copy_src(samples, row, kind)?;
                }
            }
        }
        Some(())
    }))
}

trait WindowRows {
    fn row(&self, index: usize) -> &[u16; 28];
}

impl WindowRows for [&[u16; 28]; WINDOW_ROWS] {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn row(&self, index: usize) -> &[u16; 28] {
        self.get(index).copied().unwrap_or(&[0; 28])
    }
}

struct TiledWindow<'a>(&'a [u16; TILE_SPAN]);

impl WindowRows for TiledWindow<'_> {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn row(&self, index: usize) -> &[u16; 28] {
        self.0
            .get(index * TILE_STRIDE..)
            .and_then(<[u16]>::first_chunk)
            .unwrap_or(&[0; 28])
    }
}

const TAP_COLUMN_REACH: [usize; TAP_REACH + 1] = {
    let mut reach = [0; TAP_REACH + 1];
    let mut k = 0;
    while k < GDF_COORDS.len() {
        let (dy, dx) = GDF_COORDS[k];
        if dx.unsigned_abs() > reach[dy as usize] {
            reach[dy as usize] = dx.unsigned_abs();
        }
        k += 1;
    }
    reach
};

#[inline]
fn window_range<S: Simd, W: WindowRows>(
    simd: S,
    window: &W,
    limit: u16,
    range: impl Fn(u16x16<S>, u16x16<S>) -> u16,
) -> u16 {
    splot_core::in_scope!(simd, {
        let (mut low, mut high) = (u16x16::splat(simd, u16::MAX), u16x16::splat(simd, 0));
        macro_rules! rows_range {
            ($($row:literal)*) => {
                $({
                    const ROW: usize = $row;
                    const REACH: usize = {
                        let (above, below) = (ROW.abs_diff(TAP_REACH), ROW.abs_diff(TAP_REACH + 1));
                        TAP_COLUMN_REACH[if above < below { above } else { below }]
                    };
                    let row = window.row(ROW);
                    if REACH == 0 {
                        let samples = u16x16::from_slice(simd, &row[TAP_REACH..TAP_REACH + 16]);
                        low = low.min(samples);
                        high = high.max(samples);
                    } else {
                        for col in [TAP_REACH - REACH, TAP_REACH + REACH] {
                            let samples = u16x16::from_slice(simd, &row[col..col + 16]);
                            low = low.min(samples);
                            high = high.max(samples);
                        }
                    }
                })*
            };
        }
        rows_range!(6 7);
        if range(low, high) > limit {
            return ROUGH;
        }
        rows_range!(0 1 2 3 4 5 8 9 10 11 12 13);
        let r = range(low, high);
        if r > limit { ROUGH } else { r }
    })
}

const LANE_BITS: [u16; 16] = [
    1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
];
const LINEAR_RANGE: u16 = 255;
const CLIP_RANGE: u16 = 511;
const ROUGH: u16 = u16::MAX;

#[rustfmt::skip]
const TAP_GROUPS: [&[usize]; 8] = [
    &[0, 12], &[1, 13], &[2, 14], &[3, 15], &[4, 6, 7, 11], &[8, 10], &[9, 17], &[5, 16],
];

static GDF_INTRA_ERROR_I8: [[i8; 4096]; 6] = {
    let mut table = [[0; 4096]; 6];
    let mut index = 0;
    while index < 6 * 4096 {
        let value = GDF_INTRA_ERROR[index / 4096][index % 4096];
        assert!(value == value as i8 as i32);
        table[index / 4096][index % 4096] = value as i8;
        index += 1;
    }
    table
};

static GDF_INTER_ERROR_I8: [[[i8; 1024]; 6]; 5] = {
    let mut table = [[[0; 1024]; 6]; 5];
    let mut index = 0;
    while index < 5 * 6 * 1000 {
        let (reference, qp, entry) = (index / 6000, index / 1000 % 6, index % 1000);
        let value = GDF_INTER_ERROR[reference][qp][entry];
        assert!(value == value as i8 as i32);
        table[reference][qp][entry] = value as i8;
        index += 1;
    }
    table
};

#[expect(clippy::inline_always)]
#[inline(always)]
fn errors(block: &GdfRunConfig, pos: &[u16; 16]) -> [i8; 16] {
    let table = error_table(block).unwrap_or_default();
    pos.map(|pos| {
        table
            .get(usize::from(pos) & (table.len() - 1))
            .copied()
            .unwrap_or(0)
    })
}

fn error_table(block: &GdfRunConfig) -> Option<&'static [i8]> {
    if block.ref_dst_idx == GDF_INTRA_REF_DST {
        GDF_INTRA_ERROR_I8
            .get(block.qp_idx)
            .map(<[i8; 4096]>::as_slice)
    } else {
        GDF_INTER_ERROR_I8
            .get(block.ref_dst_idx - 1)?
            .get(block.qp_idx)
            .map(<[i8; 1024]>::as_slice)
    }
}

const fn pair_bound(weights: &[[i16; 4]]) -> i32 {
    let (mut total, mut mag, mut i) = (0, 0, 0);
    while i < weights.len() {
        let w = weights[i][0] as i32;
        total += w;
        mag += w.abs();
        i += 1;
    }
    mag + total.abs()
}

const fn first_range(digit: i32, bias: i32, step: i32, scale: i32) -> i32 {
    let base = round2_signed_i32(bias * scale, 15);
    assert!(base >= -scale && base < scale);
    if digit == base {
        return 0;
    }
    let direction = if digit < base { -1 } else { 1 };
    let (mut low, mut high) = (0, LINEAR_RANGE as i32 + 1);
    while high - low > 1 {
        let mid = (low + high) / 2;
        let value = round2_signed_i32((bias + direction * step * mid) * scale, 15);
        if direction * value >= direction * digit {
            high = mid;
        } else {
            low = mid;
        }
    }
    high
}

#[derive(Clone, Copy)]
struct ZeroLimits {
    first_change: [i16; 8],
    gradient_step: i32,
}

const ZERO_LIMITS: [[ZeroLimits; 6]; 6] = {
    let mut tables = [[ZeroLimits {
        first_change: [LINEAR_RANGE as i16 + 1; 8],
        gradient_step: 0,
    }; 6]; 6];
    let mut i = 0;
    while i < 36 {
        let (r, q) = (i / 6, i % 6);
        let scale = if r == GDF_INTRA_REF_DST { 8 } else { 5 };
        let radix = (2 * scale) as usize;
        let weights = &GDF_WEIGHT[r][q];
        let table = &mut tables[r][q];
        table.gradient_step = pair_bound(weights[2].split_at(GDF_COORDS.len()).1);
        let limits = &mut table.first_change;
        let mut ranges = [[0; 16]; 3];
        let mut axis = 0;
        while axis < 3 {
            let (spatial, gradient) = weights[axis].split_at(GDF_COORDS.len());
            let step = pair_bound(spatial) + pair_bound(gradient);
            let mut j = 0;
            while j < radix {
                ranges[axis][j] = first_range(j as i32 - scale, GDF_BIAS[r][q][axis], step, scale);
                j += 1;
            }
            axis += 1;
        }
        let mut pos = 0;
        while pos < radix * radix * radix {
            let error = if r == GDF_INTRA_REF_DST {
                GDF_INTRA_ERROR_I8[q][pos]
            } else {
                GDF_INTER_ERROR_I8[r - 1][q][pos]
            };
            if error != 0 {
                let (a, b, c) = (
                    ranges[0][pos / radix / radix],
                    ranges[1][pos / radix % radix],
                    ranges[2][pos % radix],
                );
                let ab = if a > b { a } else { b };
                let needed = if ab > c { ab } else { c };
                let abs_e = error.unsigned_abs() as usize;
                let at = if abs_e > 8 { 7 } else { abs_e - 1 };
                if needed < limits[at] as i32 {
                    limits[at] = needed as i16;
                }
            }
            pos += 1;
        }
        let mut j = 7;
        while j > 0 {
            limits[j - 1] = if limits[j - 1] > limits[j] {
                limits[j]
            } else {
                limits[j - 1]
            };
            j -= 1;
        }
        i += 1;
    }
    tables
};

fn zero_limits(block: &GdfRunConfig) -> (i32, i32) {
    let (r, q) = (block.ref_dst_idx, block.qp_idx);
    let max_error = ((1 << (11 - block.bit_depth.bits())) - 1) / block.pix_scale;
    let table = &ZERO_LIMITS[r][q];
    let bound = i32::from(table.first_change[max_error as usize]) - 1;
    (bound, bound * table.gradient_step)
}

#[repr(C, align(32))]
struct GdfSymParams {
    group_bounds: [u16; 16],
    lane_alpha: [[u16; 8]; GDF_COORDS.len() / 2],
    lane_weights: [[[i16; 8]; GDF_COORDS.len() / 2]; 3],
    clip_offsets: [[i32; 8]; 3],
    bias: [i32; 3],
    scale: i16,
    #[cfg(target_arch = "x86_64")]
    slot: inlane::SlotParams,
    zero_range: i32,
    zero_gradient: i32,
}

impl GdfSymParams {
    #[cfg(test)]
    fn keeps_flat(&self) -> bool {
        self.zero_range >= 0
    }

    #[inline]
    fn unchanged<S: Simd>(&self, range: u16, classes: i32x8<S>) -> bool {
        i32::from(range) <= self.zero_range
            && (classes >> 2).abs().simd_le(self.zero_gradient).all_true()
    }

    fn new(block: &GdfRunConfig) -> Self {
        let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
        let table = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
        let scale: i16 = if block.ref_dst_idx == GDF_INTRA_REF_DST {
            8
        } else {
            5
        };
        let bias = GDF_BIAS[block.ref_dst_idx][block.qp_idx];
        let (zero_range, zero_gradient) = zero_limits(block);
        let weight = |sum: usize, k: usize, class: usize| {
            table[if sum < 2 { sum ^ (class & 1) } else { sum }][k][class] * 2 * scale
        };
        Self {
            group_bounds: core::array::from_fn(|lane| {
                let taps = TAP_GROUPS[lane % TAP_GROUPS.len()];
                let bound = if lane < TAP_GROUPS.len() {
                    LINEAR_RANGE
                } else {
                    u16::MAX
                };
                taps.iter().fold(bound, |bound, &k| bound.min(alpha[k][0]))
            }),
            lane_alpha: core::array::from_fn(|pair| {
                core::array::from_fn(|lane| alpha[2 * pair + lane / 4][lane % 4])
            }),
            lane_weights: core::array::from_fn(|sum| {
                core::array::from_fn(|pair| {
                    core::array::from_fn(|lane| weight(sum, 2 * pair + lane / 4, lane % 4))
                })
            }),
            clip_offsets: core::array::from_fn(|sum| {
                core::array::from_fn(|lane| {
                    let class = lane % 4;
                    (0..GDF_COORDS.len()).fold(0, |offset, k| {
                        offset + 2 * i32::from(alpha[k][class]) * i32::from(weight(sum, k, class))
                    })
                })
            }),
            bias,
            scale,
            #[cfg(target_arch = "x86_64")]
            slot: inlane::SlotParams::new(block, scale),
            zero_range,
            zero_gradient,
        }
    }
}

const LANE_ZERO_WEIGHTS: u64 = {
    let mut mask = 0;
    let mut bit = 0;
    while bit < 3 * GDF_COORDS.len() {
        let (sum, k) = (bit / GDF_COORDS.len(), bit % GDF_COORDS.len());
        let mut zero = true;
        let mut table = 0;
        while table < GDF_WEIGHT.len() * GDF_WEIGHT[0].len() {
            let weights = &GDF_WEIGHT[table / GDF_WEIGHT[0].len()][table % GDF_WEIGHT[0].len()];
            let mut class = 0;
            while class < 4 {
                let row = if sum < 2 { sum ^ (class & 1) } else { sum };
                zero &= weights[row][k][class] == 0;
                class += 1;
            }
            table += 1;
        }
        if zero {
            mask |= 1 << bit;
        }
        bit += 1;
    }
    mask
};

trait RowPairs<S: Simd>: Copy {
    #[cfg(test)]
    fn registration(
        self,
        isa: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>);

    fn rows<W: WindowRows, R: RowSink>(
        self,
        simd: S,
        window: &W,
        sink: R,
        classes: i32x8<S>,
        block_params: (&GdfRunConfig, &GdfSymParams),
    );
}

#[derive(Clone, Copy)]
struct Rough;

impl<S: Simd> RowPairs<S> for Rough {
    #[cfg(test)]
    fn registration(
        self,
        isa: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>) {
        (
            format!("gdf.fearless.{isa}"),
            crate::kernel_timing::KernelSource::generic(isa.as_str()),
        )
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn rows<W: WindowRows, R: RowSink>(
        self,
        simd: S,
        window: &W,
        sink: R,
        classes: i32x8<S>,
        (block, params): (&GdfRunConfig, &GdfSymParams),
    ) {
        sym_rows_with(simd, window, sink, classes, block, params);
    }
}

type HalfSums<S> = [i32x8<S>; 3];

#[inline(never)]
fn rough_half<S: Simd, W: WindowRows, const HALF: usize, const CLIP: bool, const COMB: bool>(
    simd: S,
    window: &W,
    (index, odd): (u8x16<S>, mask16x8<S>),
    init: &HalfSums<S>,
    (pos, params): (&mut [[u16; 16]; 2], &GdfSymParams),
) {
    splot_core::in_scope!(simd, {
        let mut sums = [*init, *init];
        let load = {
            #[inline(always)]
            |row: usize, col: usize| -> i16x8<S> {
                let row = window.row(row);
                u16x8::from_slice(simd, &row[col + 8 * HALF..col + 8 * HALF + 8]).bitcast()
            }
        };
        let lookup = {
            #[inline(always)]
            |table: &[u16; 8], odd: bool| -> i16x8<S> {
                let table = u16x8::from_slice(simd, table).bitcast::<u8x16<S>>();
                let index = if odd { index + 8 } else { index };
                simd.swizzle_dyn_within_blocks_u8x16(table, index).bitcast()
            }
        };
        let lookup_weight = {
            #[inline(always)]
            |table: &[i16; 8], odd: bool| -> i16x8<S> {
                let table = i16x8::from_slice(simd, table).bitcast::<u8x16<S>>();
                let index = if odd { index + 8 } else { index };
                simd.swizzle_dyn_within_blocks_u8x16(table, index).bitcast()
            }
        };
        let centers = [load(TAP_REACH, TAP_REACH), load(TAP_REACH + 1, TAP_REACH)];
        let zero = i16x8::splat(simd, 0);
        macro_rules! taps {
            ($($k:literal)*) => {$({
                const K: usize = $k;
                let (dy, dx) = GDF_COORDS[K];
                let alpha = lookup(&params.lane_alpha[K / 2], K & 1 != 0);
                let low = zero - alpha;
                let weights: [i16x8<S>; 3] = core::array::from_fn(|sum| {
                    if LANE_ZERO_WEIGHTS >> (sum * GDF_COORDS.len() + K) & 1 == 0 {
                        lookup_weight(&params.lane_weights[sum][K / 2], K & 1 != 0)
                    } else {
                        zero
                    }
                });
                for (row, (center, sums)) in centers.iter().zip(&mut sums).enumerate() {
                    let at = TAP_REACH + row;
                    let above = load(at - dy as usize, (TAP_REACH as isize - dx) as usize);
                    let below = load(at + dy as usize, (TAP_REACH as isize + dx) as usize);
                    let comb = if CLIP && !COMB {
                        let high = (*center + alpha).bitcast::<u16x8<S>>();
                        let twice = (alpha + alpha).bitcast::<u16x8<S>>();
                        let above = high.saturating_sub(above.bitcast::<u16x8<S>>()).min(twice);
                        let below = high.saturating_sub(below.bitcast::<u16x8<S>>()).min(twice);
                        (above + below).bitcast::<i16x8<S>>()
                    } else {
                        let (above, below) = (above - *center, below - *center);
                        let (above, below) = if CLIP {
                            (above.max(low).min(alpha), below.max(low).min(alpha))
                        } else {
                            (above, below)
                        };
                        let comb = above + below;
                        if COMB {
                            comb.max(i16x8::splat(simd, -512)).min(i16x8::splat(simd, 511))
                        } else {
                            comb
                        }
                    };
                    for (sum, (total, weight)) in sums.iter_mut().zip(weights).enumerate() {
                        if LANE_ZERO_WEIGHTS >> (sum * GDF_COORDS.len() + K) & 1 == 0 {
                            let (first, second) = comb.widening_mul(weight);
                            let product = simd.combine_i32x4(first, second);
                            *total = if CLIP && !COMB { *total - product } else { *total + product };
                        }
                    }
                }
            })*};
        }
        taps!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17);
        for (sums, pos) in sums.into_iter().zip(pos) {
            rough_index(simd, sums, odd, params).store_slice(&mut pos[8 * HALF..8 * HALF + 8]);
        }
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn rough_index<S: Simd>(
    simd: S,
    sums: HalfSums<S>,
    odd: mask16x8<S>,
    params: &GdfSymParams,
) -> u16x8<S> {
    let scale = params.scale;
    let [first, second, third] = sums.map(|sum| {
        let rounded = (sum + (sum >> 31) + (1 << 15)).bitcast::<i16x16<S>>();
        let (low, high) = simd.split_i16x16(rounded);
        simd.unzip_high_i16x8(low, high)
            .clamp(i16x8::splat(simd, -scale), i16x8::splat(simd, scale - 1))
    });
    let (first, second) = (odd.select(second, first), odd.select(first, second));
    let radix = 2 * scale;
    let offset = (scale * radix + scale) * radix + scale;
    ((first * radix + second) * radix + third + offset).bitcast()
}

const HALF_INDEX: [u8; 16] = [0, 1, 0, 1, 4, 5, 4, 5, 8, 9, 8, 9, 12, 13, 12, 13];

#[inline(never)]
fn rough_rows<S: Simd, W: WindowRows, R: RowSink>(
    simd: S,
    window: &W,
    mut sink: R,
    classes: i32x8<S>,
    (clipped, range): (u8, u16),
    block: &GdfRunConfig,
    params: &GdfSymParams,
) {
    splot_core::in_scope!(simd, {
        let factor = 2 * i32::from(params.scale);
        let odd = (classes & 1).simd_ne(i32x8::splat(simd, 0));
        let [b0, b1, b2] = params.bias.map(|bias| i32x8::splat(simd, bias * factor));
        let sums = [
            odd.select(b1, b0),
            odd.select(b0, b1),
            (classes >> 2) * factor + b2,
        ];
        let class = (classes & 3) * 0x202 + 0x100;
        let (low, high) = simd.split_u8x32(class.bitcast::<u8x32<S>>());
        let pattern = u8x16::from_slice(simd, &HALF_INDEX);
        let index = [low, high].map(|blocks| simd.swizzle_dyn_within_blocks_u8x16(blocks, pattern));
        let parity =
            index.map(|index| (index.bitcast::<u16x8<S>>() & 2).simd_ne(u16x8::splat(simd, 0)));
        let init = {
            #[inline(always)]
            |half: usize, sums: &[i32x8<S>; 3]| -> HalfSums<S> {
                sums.map(|sum| {
                    let (first, second) = simd.interleave_i32x8(sum, sum);
                    if half == 0 { first } else { second }
                })
            }
        };
        let mut pos = [[0; 16]; 2];
        macro_rules! halves {
            ($clip:literal, $comb:literal, $sums:expr) => {{
                rough_half::<S, W, 0, $clip, $comb>(
                    simd,
                    window,
                    (index[0], parity[0]),
                    &init(0, $sums),
                    (&mut pos, params),
                );
                rough_half::<S, W, 1, $clip, $comb>(
                    simd,
                    window,
                    (index[1], parity[1]),
                    &init(1, $sums),
                    (&mut pos, params),
                );
            }};
        }
        match (clipped != 0, range > LINEAR_RANGE) {
            _ if range == 0 => {
                for half in 0..2 {
                    rough_index(simd, init(half, &sums), parity[half], params)
                        .store_slice(&mut pos[0][8 * half..8 * half + 8]);
                }
                pos[1] = pos[0];
            }
            (true, true) => halves!(true, true, &sums),
            (true, false) => {
                let offsets = ((classes & 3) * 0x0404_0404 + 0x0302_0100).bitcast::<u8x32<S>>();
                let sums = core::array::from_fn(|sum| {
                    let table = i32x8::from_slice(simd, &params.clip_offsets[sum]).bitcast();
                    let offset = simd.swizzle_dyn_within_blocks_u8x32(table, offsets);
                    sums[sum] + offset.bitcast::<i32x8<S>>()
                });
                halves!(true, false, &sums);
            }
            (false, true) => halves!(false, true, &sums),
            (false, false) => halves!(false, false, &sums),
        }
        sink.row(simd, 0, &pos[0], block);
        sink.row(simd, 1, &pos[1], block);
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn residuals<S: Simd>(error: i16x16<S>, block: &GdfRunConfig) -> i16x16<S> {
    let scaled = error * block.pix_scale as i16;
    let rounding = 12 - u32::from(block.bit_depth.bits());
    if rounding == 0 {
        scaled
    } else {
        (scaled + (1 << (rounding - 1)) + (scaled >> 15)) >> rounding
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn apply_residuals<S: Simd, O: GdfSample>(
    simd: S,
    residual: i16x16<S>,
    output: &mut [O; 16],
    block: &GdfRunConfig,
) {
    let base = O::load(simd, output).bitcast::<i16x16<S>>();
    let filtered = (base + residual)
        .max(i16x16::splat(simd, 0))
        .min(i16x16::splat(simd, block.max_sample as i16));
    O::store(simd, filtered, output);
}

trait GdfSample: Copy + Default {
    fn load<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S>;
    fn store<S: Simd>(simd: S, lanes: i16x16<S>, samples: &mut [Self; 16]);
    fn add_residuals<S: Simd>(simd: S, residuals: &[i8], output: &mut [Self], block: &GdfRunConfig);
}

impl GdfSample for u16 {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn load<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S> {
        u16x16::from_slice(simd, samples)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn store<S: Simd>(_simd: S, lanes: i16x16<S>, samples: &mut [Self; 16]) {
        lanes.bitcast::<u16x16<S>>().store_slice(samples);
    }

    fn add_residuals<S: Simd>(
        simd: S,
        residuals: &[i8],
        output: &mut [Self],
        block: &GdfRunConfig,
    ) {
        splot_core::in_scope!(simd, {
            let (residuals, _) = residuals.as_chunks::<16>();
            let (output, _) = output.as_chunks_mut::<16>();
            for (residuals, output) in residuals.iter().zip(output) {
                let (low, high) = simd.widen_i8x16(i8x16::from_slice(simd, residuals));
                apply_residuals(simd, simd.combine_i16x8(low, high), output, block);
            }
        });
    }
}

impl GdfSample for u8 {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn load<S: Simd>(simd: S, samples: &[Self; 16]) -> u16x16<S> {
        let (low, high) = simd.widen_u8x16(u8x16::from_slice(simd, samples));
        simd.combine_u16x8(low, high)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn store<S: Simd>(simd: S, lanes: i16x16<S>, samples: &mut [Self; 16]) {
        let (low, high) = simd.split_u16x16(lanes.bitcast());
        simd.narrow_u16x8(low, high).store_slice(samples);
    }

    fn add_residuals<S: Simd>(
        simd: S,
        residuals: &[i8],
        output: &mut [Self],
        _block: &GdfRunConfig,
    ) {
        splot_core::in_scope!(simd, {
            let (residual_pairs, residuals) = residuals.as_chunks::<32>();
            let (output_pairs, output) = output.as_chunks_mut::<32>();
            for (residuals, output) in residual_pairs.iter().zip(output_pairs) {
                let samples = (u8x32::from_slice(simd, output) ^ 0x80).bitcast::<i8x32<S>>();
                let sum = samples.saturating_add(i8x32::from_slice(simd, residuals));
                (sum.bitcast::<u8x32<S>>() ^ 0x80).store_slice(output);
            }
            if let (Some(residuals), Some(output)) =
                (residuals.first_chunk::<16>(), output.first_chunk_mut())
            {
                let samples = (u8x16::from_slice(simd, output) ^ 0x80).bitcast::<i8x16<S>>();
                let sum = samples.saturating_add(i8x16::from_slice(simd, residuals));
                (sum.bitcast::<u8x16<S>>() ^ 0x80).store_array(output);
            }
        });
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn sym_rows_with<S: Simd, W: WindowRows, R: RowSink>(
    simd: S,
    window: &W,
    mut sink: R,
    classes: i32x8<S>,
    block: &GdfRunConfig,
    params: &GdfSymParams,
) {
    let range = window_range(simd, window, CLIP_RANGE, |low, high| {
        simd.reduce_max_u16x16(high) - simd.reduce_min_u16x16(low)
    });
    if params.unchanged(range, classes) {
        sink.keep(simd);
        return;
    }
    let below = u16x16::from_slice(simd, &params.group_bounds).simd_lt(u16x16::splat(simd, range));
    let bits = u16x16::from_slice(simd, &LANE_BITS);
    let groups = simd.reduce_sum_u16x16(below.select(bits, u16x16::splat(simd, 0)));
    rough_rows(
        simd,
        window,
        sink,
        classes,
        ((groups >> 8) as u8, range),
        block,
        params,
    );
}

trait RowSink {
    fn row<S: Simd>(&mut self, simd: S, row: usize, pos: &[u16; 16], block: &GdfRunConfig);
    fn keep<S: Simd>(&mut self, simd: S);
}

impl<O: GdfSample> RowSink for [&mut [O; 16]; 2] {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn row<S: Simd>(&mut self, simd: S, row: usize, pos: &[u16; 16], block: &GdfRunConfig) {
        if let Some(output) = self.get_mut(row) {
            let (low, high) = simd.widen_i8x16(i8x16::from_slice(simd, &errors(block, pos)));
            let residual = residuals(simd.combine_i16x8(low, high), block);
            apply_residuals(simd, residual, output, block);
        }
    }

    #[inline(always)]
    fn keep<S: Simd>(&mut self, _simd: S) {}
}

struct ErrorRows<'a>([&'a mut [i8; 16]; 2], &'a [i8; 1 << 16]);

impl RowSink for ErrorRows<'_> {
    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn row<S: Simd>(&mut self, simd: S, row: usize, pos: &[u16; 16], _block: &GdfRunConfig) {
        if let Some(errors) = self.0.get_mut(row) {
            #[cfg(not(target_arch = "aarch64"))]
            {
                _ = simd;
                for (error, &pos) in errors.iter_mut().zip(pos) {
                    *error = self.1[usize::from(pos)];
                }
            }
            #[cfg(target_arch = "aarch64")]
            let pos = u16x16::from_slice(simd, pos).bitcast::<fearless_simd::u64x4<S>>();
            #[cfg(target_arch = "aarch64")]
            for (errors, pos) in errors
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(pos.as_chunks::<2>().0)
            {
                let word = pos.iter().rev().fold(0u64, |word, &lanes| {
                    (0..4).rev().fold(word, |word, lane| {
                        word << 8
                            | u64::from(self.1[usize::from((lanes >> (16 * lane)) as u16)] as u8)
                    })
                });
                *errors = word.to_le_bytes().map(|byte| byte as i8);
            }
        }
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn keep<S: Simd>(&mut self, simd: S) {
        for errors in &mut self.0 {
            i8x16::splat(simd, 0).store_slice(&mut errors[..]);
        }
    }
}

macro_rules! with_row_pairs {
    ($backend:expr, $target:expr, |$simd:ident, $pairs:ident| $body:expr) => {
        'selected: {
            #[cfg(target_arch = "x86_64")]
            if $target && let Some($simd) = $backend.avx2_token() {
                let $pairs = inlane::InLane;
                break 'selected splot_core::in_scope!($simd, $body);
            }
            #[cfg(not(target_arch = "x86_64"))]
            let _ = $target;
            let $pairs = Rough;
            break 'selected splot_core::with_simd!($backend, $simd => $body);
        }
    };
}

#[expect(clippy::too_many_arguments)]
fn sym_rows_narrow<O: GdfSample>(
    backend: SimdBackend,
    rows: &[&[u16]; WINDOW_ROWS],
    x: usize,
    width: usize,
    [top, bottom]: [&mut [O]; 2],
    classes: &[i32; 8],
    block: &GdfRunConfig,
    params: &GdfSymParams,
) -> Option<()> {
    let mut window = [[0; 28]; WINDOW_ROWS];
    for (padded, row) in window.iter_mut().zip(rows) {
        let samples = row.get(x..x.checked_add(width + 2 * TAP_REACH)?)?;
        padded.get_mut(..samples.len())?.copy_from_slice(samples); // splot-copy-ok: stage sub-16 right-tail GDF tap window for SIMD evaluation
    }
    let (top, bottom) = (top.get_mut(..width)?, bottom.get_mut(..width)?);
    let mut output = [[O::default(); 16]; 2];
    output[0][..width].copy_from_slice(top); // splot-copy-ok: stage sub-16 right-tail GDF output rows
    output[1][..width].copy_from_slice(bottom); // splot-copy-ok: stage sub-16 right-tail GDF output rows
    let [first, second] = &mut output;
    let win_refs = window.each_ref();
    with_row_pairs!(backend, true, |simd, pairs| {
        pairs.rows(
            simd,
            &win_refs,
            [first, second],
            i32x8::from_slice(simd, classes),
            (block, params),
        );
    });
    top.copy_from_slice(&output[0][..width]); // splot-copy-ok: write back sub-16 right-tail GDF output rows
    bottom.copy_from_slice(&output[1][..width]); // splot-copy-ok: write back sub-16 right-tail GDF output rows
    Some(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn copy_shifted_with<S: Simd, T: GdfSample>(simd: S, src: &[T], dst: &mut [u16], shift: u32) {
    let len = src.len().min(dst.len());
    let chunk = |samples: &[T; 16], out: &mut [u16; 16]| {
        (T::load(simd, samples) << shift).store_array(out);
    };
    let (src, dst) = (&src[..len], &mut dst[..len]);
    if let (Some(last), Some(last_out)) = (src.last_chunk(), dst.last_chunk_mut()) {
        chunk(last, last_out);
        let (dst, _) = dst.as_chunks_mut::<16>();
        for (samples, out) in src.as_chunks::<16>().0.iter().zip(dst) {
            chunk(samples, out);
        }
    } else if let (Some(first), Some(last)) = (src.first_chunk::<8>(), src.last_chunk::<8>()) {
        let (mut pair, mut out) = ([T::default(); 16], [0; 16]);
        pair[..8].copy_from_slice(first); // splot-copy-ok: stage 8..16 sample tail into one 16-lane SIMD shift vector
        pair[8..].copy_from_slice(last); // splot-copy-ok: stage 8..16 sample tail into one 16-lane SIMD shift vector
        chunk(&pair, &mut out);
        dst[..8].copy_from_slice(&out[..8]); // splot-copy-ok: write back shifted 8..16 sample tail
        dst[len - 8..].copy_from_slice(&out[8..]); // splot-copy-ok: write back shifted 8..16 sample tail
    } else {
        let (mut padded, mut out) = ([T::default(); 16], [0; 16]);
        padded[..len].copy_from_slice(&src[..len]); // splot-copy-ok: stage sub-8 sample tail into one 16-lane SIMD shift vector
        chunk(&padded, &mut out);
        dst[..len].copy_from_slice(&out[..len]); // splot-copy-ok: write back shifted sub-8 sample tail
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn gradients<S: Simd>(simd: S, rows: [&[u16; 18]; 3]) -> [i16x16<S>; 4] {
    let load = |row: &[u16; 18], offset: usize| -> i16x16<S> {
        u16x16::from_slice(simd, &row[offset..offset + 16]).bitcast()
    };
    let [above, center, below] = rows;
    let mid = load(center, 1);
    let twice = mid + mid;
    let grad = |before: i16x16<S>, after: i16x16<S>| (twice - (before + after)).abs();
    [
        grad(load(above, 1), load(below, 1)),
        grad(load(center, 0), load(center, 2)),
        grad(load(above, 0), load(below, 2)),
        grad(load(below, 0), load(above, 2)),
    ]
}

#[inline(always)]
fn tiled_gradient_sources(rows: &[[u16; TILE_STRIDE]; 4]) -> impl Iterator<Item = [&[u16; 18]; 4]> {
    const START: usize = TAP_REACH - 2;
    const _: () = assert!(START + TILE_COLS + 18 <= TILE_STRIDE);
    let [a, b, c, d] = rows
        .each_ref()
        .map(|row| row[START..].array_windows::<18>().step_by(16));
    a.zip(b.zip(c.zip(d))).map(|(a, (b, (c, d)))| [a, b, c, d])
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pair_gradients<S: Simd>(simd: S, chunks: [&[u16; 18]; 4]) -> [i16x16<S>; 4] {
    let [a, b, c, d] = chunks;
    let first = gradients(simd, [a, b, c]);
    let second = gradients(simd, [b, c, d]);
    core::array::from_fn(|i| first[i] + second[i])
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn store_gradients<S: Simd>(grad: [i16x16<S>; 4], out: &mut GradChunk) {
    for (dir, out) in grad.into_iter().zip(out) {
        dir.bitcast::<u16x16<S>>().store_array(out);
    }
}

#[inline(never)]
fn classify_tiled_gradient_row<S: Simd>(
    simd: S,
    rows: &[[u16; TILE_STRIDE]; 4],
    current: &mut [GradChunk],
    previous: &[GradChunk],
    classes: &mut [[i32; 8]],
    tables: &[[i16; 16]; 4],
) -> Option<()> {
    const START: usize = TAP_REACH - 2;
    const _: () = assert!(START + TILE_COLS + 18 <= TILE_STRIDE);
    if classes.len() > TILE_COLS / 16 {
        return None;
    }
    splot_core::in_scope!(simd, {
        let scan = {
            #[inline(always)]
            |chunk: usize, out: &mut GradChunk, previous: &GradChunk| {
                let start = START + 16 * chunk;
                let rows = rows.each_ref().map(|row| {
                    row.get(start..)
                        .and_then(<[u16]>::first_chunk::<18>)
                        .unwrap_or(&[0; 18])
                });
                let grad = pair_gradients(simd, rows);
                store_gradients(grad, out);
                splot_core::simd::lanes_from_fn(
                    #[inline(always)]
                    |d| grad[d] + u16x16::from_slice(simd, &previous[d]).bitcast::<i16x16<S>>(),
                )
            }
        };
        let (first, current) = current.split_first_mut()?;
        let (prior, previous) = previous.split_first()?;
        let mut sum = scan(0, first, prior);
        for (i, ((classes, current), previous)) in
            classes.iter_mut().zip(current).zip(previous).enumerate()
        {
            let next = scan(i + 1, current, previous);
            *classes = classify_chunk(simd, sum, next, tables).to_array();
            sum = next;
        }
        Some(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn classify_chunk<S: Simd>(
    simd: S,
    sums: [i16x16<S>; 4],
    next: [i16x16<S>; 4],
    tables: &[[i16; 16]; 4],
) -> i32x8<S> {
    let columns = |d: usize| sums[d] + simd.slide_i16x16::<2>(sums[d], next[d]);
    let pair = |d: usize, class_bit: i16| {
        let (a, b) = (columns(d), columns(d + 1));
        let strengths = simd.unzip_low_i16x16(a, b) + simd.unzip_high_i16x16(a, b);
        let (a, b) = simd.split_i16x16(strengths);
        let index = a
            .simd_le(b)
            .select(i16x8::splat(simd, class_bit), i16x8::splat(simd, 0));
        let packed = simd.combine_i16x8(a.zip_low(b), a.zip_high(b)) >> 4;
        let clipped = packed.min(i16x16::from_slice(simd, &tables[d]));
        (
            index,
            simd.pairwise_dot_product_i16x16(clipped, i16x16::from_slice(simd, &tables[d + 1])),
        )
    };
    let (first, bias0) = pair(0, 1);
    let (second, bias1) = pair(2, 2);
    let (low, high) = (first | second).widen();
    let index = simd.combine_i32x4(low, high);
    ((bias0 + bias1) << 2) | index
}

fn class_tables(block: &GdfRunConfig) -> [[i16; 16]; 4] {
    let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx][GDF_COORDS.len()..];
    let weight = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx][2][GDF_COORDS.len()..];
    core::array::from_fn(|table| {
        core::array::from_fn(|lane| {
            let direction = (table & 2) + (lane & 1);
            if table & 1 == 0 {
                alpha[direction][0] as i16
            } else {
                weight[direction][0]
            }
        })
    })
}

struct RunParams {
    sym: GdfSymParams,
    classes: [[i16; 16]; 4],
}

impl RunParams {
    fn new(block: &GdfRunConfig) -> Self {
        Self {
            sym: GdfSymParams::new(block),
            classes: class_tables(block),
        }
    }
}

#[inline(never)]
fn filter_run<O: GdfSample>(
    backend: SimdBackend,
    source: &[u16],
    run: (&GdfRunConfig, &RunParams),
    output: &mut [O],
    scratch: &mut ClassScratch,
) -> Option<()> {
    with_row_pairs!(backend, true, |simd, pairs| filter_run_with(
        backend, simd, pairs, source, run, output, scratch,
    ))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn filter_run_with<S: Simd, P: RowPairs<S>, O: GdfSample>(
    backend: SimdBackend,
    simd: S,
    pairs: P,
    source: &[u16],
    (block, params): (&GdfRunConfig, &RunParams),
    output: &mut [O],
    scratch: &mut ClassScratch,
) -> Option<()> {
    let run = block.width;
    if run == 0 || run > TILE_COLS || !run.is_multiple_of(2) || !block.height.is_multiple_of(2) {
        return None;
    }
    let source = source
        .as_chunks::<TILE_STRIDE>()
        .0
        .get(..block.height.checked_add(2 * TAP_REACH)?)?;
    let chunks = (run >> 1).div_ceil(8) + 1;
    let (first, second) = scratch.grads.get_mut(..2 * chunks)?.split_at_mut(chunks);
    let mut buffers = [first, second];
    let error_row = run.next_multiple_of(16);
    let (top_errors, bottom_errors) = scratch
        .errors
        .get_mut(..2 * error_row)?
        .split_at_mut(error_row);
    let key = (
        block.ref_dst_idx,
        block.qp_idx,
        block.pix_scale,
        block.bit_depth,
    );
    if scratch.table_key != Some(key) {
        scratch.table.resize(1 << 16, 0);
        let (entries, _) = scratch.table.as_chunks_mut::<16>();
        for (entries, errors) in entries
            .iter_mut()
            .zip(error_table(block)?.as_chunks::<16>().0)
        {
            let (low, high) = simd.widen_i8x16(i8x16::from_slice(simd, errors));
            let (low, high) = simd.split_i16x16(residuals(simd.combine_i16x8(low, high), block));
            simd.saturating_narrow_i16x8(low, high).store_slice(entries);
        }
        scratch.table_key = Some(key);
    }
    let table = scratch.table.first_chunk()?;
    let rows = source.get(TAP_REACH - 2..)?.first_chunk()?;
    for (source, out) in tiled_gradient_sources(rows).zip(&mut *buffers[0]) {
        store_gradients(pair_gradients(simd, source), out);
    }
    let chunk_classes = scratch.classes.get_mut(..run.div_ceil(16))?;
    let full = run / 16 * 16;
    for (row_pair, rows) in source.array_windows::<WINDOW_ROWS>().step_by(2).enumerate() {
        let [first, second] = &mut buffers;
        let (current, previous) = if row_pair & 1 == 0 {
            (second, first)
        } else {
            (first, second)
        };
        classify_tiled_gradient_row(
            simd,
            rows[TAP_REACH..].first_chunk()?,
            current,
            previous,
            chunk_classes,
            &params.classes,
        )?;
        let windows = rows.as_flattened().array_windows::<TILE_SPAN>().step_by(16);
        let errors = top_errors[..full]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(bottom_errors[..full].as_chunks_mut::<16>().0);
        for ((window, classes), (top, bottom)) in windows.zip(&*chunk_classes).zip(errors) {
            pairs.rows(
                simd,
                &TiledWindow(window),
                ErrorRows([top, bottom], table),
                i32x8::from_slice(simd, classes),
                (block, &params.sym),
            );
        }
        let start = (2 * row_pair * block.base_stride).checked_add(block.x)?;
        let (top, bottom) = output
            .get_mut(start..)?
            .split_at_mut_checked(block.base_stride)?;
        let (top, bottom) = (top.get_mut(..run)?, bottom.get_mut(..run)?);
        let (top, top_tail) = top.split_at_mut(full);
        let (bottom, bottom_tail) = bottom.split_at_mut(full);
        O::add_residuals(simd, &top_errors[..full], top, block);
        O::add_residuals(simd, &bottom_errors[..full], bottom, block);
        if full != run {
            let classes = chunk_classes.last()?;
            let rows = rows.each_ref().map(<[u16; TILE_STRIDE]>::as_slice);
            sym_rows_narrow(
                backend,
                &rows,
                full,
                run - full,
                [top_tail, bottom_tail],
                classes,
                block,
                &params.sym,
            )?;
        }
    }
    Some(())
}

#[cfg(test)]
type BoundRows<'a> = dyn Fn(&[&[u16; 28]; WINDOW_ROWS], [&mut [u16; 16]; 2], &[i32; 8], &GdfRunConfig, &GdfSymParams)
    + 'a;

#[cfg(test)]
fn with_bound_rows(
    backend: SimdBackend,
    target: bool,
    measure: impl FnOnce(&str, crate::kernel_timing::KernelSource<'_>, &BoundRows<'_>),
) {
    fn bind<S: Simd, P: RowPairs<S>>(
        simd: S,
        pairs: P,
        isa: splot_core::simd::SelectedBackend,
        measure: impl FnOnce(&str, crate::kernel_timing::KernelSource<'_>, &BoundRows<'_>),
    ) {
        let (name, source) = pairs.registration(isa);
        measure(&name, source, &|window, output, classes, block, params| {
            pairs.rows(
                simd,
                window,
                output,
                i32x8::from_slice(simd, classes),
                (block, params),
            );
        });
    }
    with_row_pairs!(backend, target, |simd, pairs| bind(
        simd,
        pairs,
        backend.kind(),
        measure
    ));
}

#[cfg(test)]
#[path = "gdf_filter/wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoopRestorationSourceBounds, PlaneId};

    fn scalar_gdf_run(
        deblocked: &[u16],
        cdef: &[u16],
        out: &mut [u16],
        bounds: &LoopRestorationPlaneBounds,
        run: &GdfRunConfig,
    ) {
        let shift = u32::from(10 - run.bit_depth.bits().min(10));
        let sample = |x: isize, y: isize| -> i32 {
            let at = bounds.sample(x, y);
            let plane = match at.source {
                LoopRestorationSource::CurrFrame => deblocked,
                LoopRestorationSource::CdefFrame => cdef,
            };
            i32::from(plane[at.y * run.frame_width + at.x]) << shift
        };
        let alpha = &GDF_ALPHA[run.ref_dst_idx][run.qp_idx];
        let weight = &GDF_WEIGHT[run.ref_dst_idx][run.qp_idx];
        let bias = GDF_BIAS[run.ref_dst_idx][run.qp_idx];
        let scale = if run.ref_dst_idx == GDF_INTRA_REF_DST {
            8
        } else {
            5
        };
        for by in (0..run.height).step_by(2) {
            for bx in (0..run.width).step_by(2) {
                let mut strengths = [0u32; 4];
                for dy in 0..4isize {
                    for dx in 0..4isize {
                        let px = (run.x + bx) as isize - 1 + dx;
                        let py = (run.y + by) as isize - 1 + dy;
                        let c = sample(px, py);
                        for (d, (oy, ox)) in [(1isize, 0isize), (0, 1), (1, 1), (-1, 1)]
                            .into_iter()
                            .enumerate()
                        {
                            strengths[d] +=
                                (2 * c - sample(px - ox, py - oy) - sample(px + ox, py + oy))
                                    .unsigned_abs();
                        }
                    }
                }
                let cls = usize::from(strengths[0] <= strengths[1])
                    | (usize::from(strengths[2] <= strengths[3]) << 1);
                let mut gbias = 0i32;
                for (d, s) in strengths.into_iter().enumerate() {
                    let k = GDF_COORDS.len() + d;
                    gbias += ((s >> 4) as i32).min(i32::from(alpha[k][cls]))
                        * i32::from(weight[2][k][cls]);
                }
                for ry in 0..2 {
                    for rx in 0..2 {
                        let px = (run.x + bx + rx) as isize;
                        let py = (run.y + by + ry) as isize;
                        let c = sample(px, py);
                        let mut acc = [0, 0, gbias];
                        for (k, &(oy, ox)) in GDF_COORDS.iter().enumerate() {
                            let a = i32::from(alpha[k][cls]);
                            let lo = (sample(px - ox, py - oy) - c).clamp(-a, a);
                            let hi = (sample(px + ox, py + oy) - c).clamp(-a, a);
                            let comb = (lo + hi).clamp(-512, 511);
                            for (i, t) in acc.iter_mut().enumerate() {
                                *t += comb * i32::from(weight[i][k][cls]);
                            }
                        }
                        let mut pos = 0usize;
                        for (i, v) in acc.into_iter().enumerate() {
                            let d = round2_signed_i32((v + bias[i]) * scale, 15)
                                .clamp(-scale, scale - 1)
                                + scale;
                            pos = pos * (scale as usize * 2) + d as usize;
                        }
                        let err = if run.ref_dst_idx == GDF_INTRA_REF_DST {
                            GDF_INTRA_ERROR[run.qp_idx][pos]
                        } else {
                            GDF_INTER_ERROR[run.ref_dst_idx - 1][run.qp_idx][pos]
                        };
                        let res = round2_signed_i32(
                            err * run.pix_scale,
                            12 - u32::from(run.bit_depth.bits()),
                        );
                        let idx = (by + ry) * run.base_stride + run.x + bx + rx;
                        out[idx] = (i32::from(out[idx]) + res).clamp(0, run.max_sample) as u16;
                    }
                }
            }
        }
    }

    #[test]
    fn gdf_run_matches_scalar_oracle_across_lane_and_tile_boundaries() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 8
        };
        let mut scratch = GdfTileScratch::default();
        for (bit_depth, ref_dst_idx, qp_idx, pix_scale) in [
            (BitDepth::Eight, 0, 2, 1),
            (BitDepth::Eight, 3, 5, 4),
            (BitDepth::Ten, 0, 0, 2),
            (BitDepth::Ten, 5, 4, 3),
        ] {
            let max_s = bit_depth.max_sample();
            for (width, height, separate) in
                [(6, 4, true), (16, 4, false), (34, 6, true), (274, 4, false)]
            {
                let bounds = LoopRestorationPlaneBounds::new(
                    PlaneId::Y,
                    &LoopRestorationSourceBounds {
                        luma_start_x: 0,
                        luma_end_x: width - 1,
                        luma_start_y: 0,
                        luma_end_y: height + 3,
                        luma_stripe_start_y: 2,
                        luma_stripe_end_y: height + 1,
                        subsampling_x: 0,
                        subsampling_y: 0,
                    },
                )
                .unwrap();
                let run = GdfRunConfig {
                    x: 0,
                    y: 2,
                    width,
                    height,
                    frame_width: width,
                    base_stride: width,
                    bit_depth,
                    qp_idx,
                    ref_dst_idx,
                    pix_scale,
                    max_sample: i32::from(max_s),
                };
                for pat in 0..4u32 {
                    let total = width * (height + 4);
                    let mut make = || -> Vec<u16> {
                        (0..total)
                            .map(|i| match pat {
                                0 => 0,
                                1 => max_s,
                                2 => {
                                    if i & 1 == 0 {
                                        0
                                    } else {
                                        max_s
                                    }
                                }
                                _ => (next() % (u32::from(max_s) + 1)) as u16,
                            })
                            .collect()
                    };
                    let deblocked = make();
                    let cdef = make();
                    let base = if separate {
                        make()[2 * width..(2 + height) * width].to_vec() // splot-copy-ok: test baseline slice
                    } else {
                        cdef[2 * width..(2 + height) * width].to_vec() // splot-copy-ok: test baseline slice
                    };
                    let mut want = base.clone();
                    scalar_gdf_run(&deblocked, &cdef, &mut want, &bounds, &run);
                    let mut got16 = base.clone();
                    let sep16 = separate.then_some((&cdef[2 * width..(2 + height) * width], width));
                    assert!(gdf_filter_run_with(
                        crate::test_backend(),
                        &bounds,
                        &run,
                        sep16,
                        &mut got16,
                        &mut scratch,
                        |src, y| {
                            let plane = match src {
                                LoopRestorationSource::CurrFrame => &deblocked,
                                LoopRestorationSource::CdefFrame => &cdef,
                            };
                            plane.get(y * width..(y + 1) * width)
                        },
                    ));
                    assert_eq!(got16, want, "u16 {bit_depth:?} w={width} pat={pat}");
                    if bit_depth == BitDepth::Eight && !separate && pat == 0 && width == 16 {
                        let bad_run = GdfRunConfig {
                            x: 6,
                            y: 1,
                            width: 2,
                            height: 2,
                            frame_width: 16,
                            base_stride: 7,
                            ..run
                        };
                        let bad_bounds = LoopRestorationPlaneBounds::new(
                            PlaneId::Y,
                            &LoopRestorationSourceBounds {
                                luma_start_x: 6,
                                luma_end_x: 7,
                                luma_start_y: 0,
                                luma_end_y: 3,
                                luma_stripe_start_y: 1,
                                luma_stripe_end_y: 2,
                                subsampling_x: 0,
                                subsampling_y: 0,
                            },
                        )
                        .unwrap();
                        let mut bad_out = vec![0u16; 15];
                        assert!(!gdf_filter_run_with(
                            crate::test_backend(),
                            &bad_bounds,
                            &bad_run,
                            None,
                            &mut bad_out,
                            &mut scratch,
                            |_, _| Some(&deblocked[..16]),
                        ));
                    }
                    if bit_depth == BitDepth::Eight {
                        let d8: Vec<u8> = deblocked.iter().map(|&v| v as u8).collect();
                        let c8: Vec<u8> = cdef.iter().map(|&v| v as u8).collect();
                        let mut got8: Vec<u8> = base.iter().map(|&v| v as u8).collect();
                        let sep8 =
                            separate.then_some((&c8[2 * width..(2 + height) * width], width));
                        assert!(gdf_filter_run_with(
                            crate::test_backend(),
                            &bounds,
                            &run,
                            sep8,
                            &mut got8,
                            &mut scratch,
                            |src, y| {
                                let plane = match src {
                                    LoopRestorationSource::CurrFrame => &d8,
                                    LoopRestorationSource::CdefFrame => &c8,
                                };
                                plane.get(y * width..(y + 1) * width)
                            },
                        ));
                        assert!(got8.iter().map(|&v| u16::from(v)).eq(want));
                    }
                }
            }
        }
    }
}
