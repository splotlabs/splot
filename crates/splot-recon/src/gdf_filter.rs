// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.5 guided detail filter (GDF) SIMD kernels and column-tile runner.

use std::sync::LazyLock;

use fearless_simd::{Simd, i8x16, i8x32, i16x16, i32x8, prelude::*, u8x16, u8x32, u16x16};
use splot_core::simd::SimdBackend;
use splot_core::tables::loop_restoration::{
    GDF_ALPHA, GDF_BIAS, GDF_INTER_ERROR, GDF_INTRA_ERROR, GDF_WEIGHT,
};

pub(super) struct GdfTables {
    intra_err: [[i8; 4096]; 6],
    inter_err: [[[i8; 1000]; 6]; 5],
    pub(super) weight: [[[[[i16; 4]; 22]; 3]; 6]; 6],
    pub(super) alpha: [[[[u16; 4]; 22]; 6]; 6],
}
const fn put_val(out: &mut [u8], st: &mut (u64, u32, usize), val: i32) {
    let (v, n) = match val {
        0 => (0, 1),
        1 => (0b001, 3),
        -1 => (0b101, 3),
        -8..=7 => (0b011 | (((val + 8) as u32) << 3), 7),
        _ => (0b111 | (((val + 512) as u32) << 3), 13),
    };
    (st.0, st.1) = (st.0 | ((v as u64) << st.1), st.1 + n);
    while st.1 >= 8 {
        if !out.is_empty() {
            out[st.2] = st.0 as u8;
        }
        (st.2, st.0, st.1) = (st.2 + 1, st.0 >> 8, st.1 - 8);
    }
}
const fn pack_gdf(out: &mut [u8]) -> usize {
    let (mut st, mut s) = ((0u64, 0u32, 0usize), 0);
    let errs: [&[i8]; 2] = [
        GDF_INTRA_ERROR.as_flattened(),
        GDF_INTER_ERROR.as_flattened().as_flattened(),
    ];
    while s < 2 {
        let (src, mut prev, mut i) = (errs[s], 0i8, 0);
        while i < src.len() {
            put_val(out, &mut st, src[i].wrapping_sub(prev) as i32);
            (prev, i) = (src[i], i + 1);
        }
        s += 1;
    }
    let w = GDF_WEIGHT.as_flattened().as_flattened();
    let (w, mut i) = (w.as_flattened().as_flattened(), 0);
    while i < w.len() {
        put_val(out, &mut st, w[i] as i32);
        i += 1;
    }
    let a = GDF_ALPHA.as_flattened().as_flattened();
    let (a, mut prev, mut i) = (a.as_flattened(), 0i32, 0);
    while i < a.len() {
        put_val(out, &mut st, a[i] as i32 - prev);
        (prev, i) = (a[i] as i32, i + 1);
    }
    if st.1 > 0 && !out.is_empty() {
        out[st.2] = st.0 as u8;
    }
    st.2 + (st.1 > 0) as usize
}
const GDF_PACKED_LEN: usize = pack_gdf(&mut []);
static GDF_PACKED: [u8; GDF_PACKED_LEN] = {
    let mut b = [0; GDF_PACKED_LEN];
    pack_gdf(&mut b);
    b
};
pub(super) fn gdf_tables() -> &'static GdfTables {
    static TABLES: LazyLock<Box<GdfTables>> = LazyLock::new(|| {
        let (mut acc, mut avail, mut idx) = (0u64, 0u32, 0usize);
        let mut next = || {
            let mut rd = |n: u32| {
                while avail < n {
                    acc |= u64::from(GDF_PACKED.get(idx).copied().unwrap_or(0)) << avail;
                    (idx, avail) = (idx + 1, avail + 8);
                }
                let v = (acc & ((1u64 << n) - 1)) as i32;
                (acc, avail) = (acc >> n, avail - n);
                v
            };
            if rd(1) == 0 {
                0
            } else {
                match rd(2) {
                    0 => 1,
                    2 => -1,
                    1 => rd(4) - 8,
                    _ => rd(10) - 512,
                }
            }
        };
        let mut out = Box::new(GdfTables {
            intra_err: [[0; 4096]; 6],
            inter_err: [[[0; 1000]; 6]; 5],
            weight: [[[[[0; 4]; 22]; 3]; 6]; 6],
            alpha: [[[[0; 4]; 22]; 6]; 6],
        });
        for dst in [
            out.intra_err.as_flattened_mut(),
            out.inter_err.as_flattened_mut().as_flattened_mut(),
        ] {
            let mut prev = 0i8;
            dst.fill_with(|| {
                prev = prev.wrapping_add(next() as i8);
                prev
            });
        }
        let w = out.weight.as_flattened_mut().as_flattened_mut();
        w.as_flattened_mut()
            .as_flattened_mut()
            .fill_with(|| next() as i16);
        let (a, mut prev) = (out.alpha.as_flattened_mut().as_flattened_mut(), 0i32);
        a.as_flattened_mut().fill_with(|| {
            prev += next();
            prev as u16
        });
        out
    });
    &TABLES
}

use crate::intra_dc_math::IntraLaneSample;
use crate::math::round2_signed_i32;
use crate::{BitDepth, LoopRestorationPlaneBounds, LoopRestorationSource, ReconSample};

#[cfg(any(not(target_arch = "aarch64"), test))]
#[path = "gdf_filter/inlane.rs"]
mod inlane;
#[cfg(target_arch = "aarch64")]
#[path = "gdf_filter/neon.rs"]
mod neon;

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

/// Each lane pair holds two directions for one 2×2 square, V/H or the diagonals.
#[derive(Clone, Default)]
#[repr(align(64))]
struct GradChunk([[i16; 16]; 2]);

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
    run_params: Option<(RunParamsKey, RunParams)>,
}

enum GdfOut<'a> {
    U8(&'a mut [u8]),
    U16(&'a mut [u16]),
}

impl<'a> GdfOut<'a> {
    fn of<T: ReconSample>(s: &'a mut [T]) -> Option<Self> {
        if T::MAX_VALUE <= 255 {
            T::u8_slice_mut(s).map(Self::U8)
        } else {
            T::u16_slice_mut(s).map(Self::U16)
        }
    }
}

enum GdfRowSource<'a, T> {
    RepeatPrev,
    InRun(usize),
    External(&'a [T]),
}

/// Filters one contiguous horizontal GDF run over `output` (rows `run.y..run.y + run.height`,
/// stride `run.base_stride`). When `separate_cdef` is `Some((samples, stride))`, post-CDEF/CCSO
/// rows inside `run.y..run.y + run.height` are read from it; otherwise they are read directly
/// from `output` one 256-column tile ahead of in-place writes. `external_row` supplies deblocked
/// (`CurrFrame`) rows and any `CdefFrame` rows outside `run.y..run.y + run.height`.
/// Returns `false` unless every row of the run is a `CdefFrame` row of `bounds`.
pub fn gdf_filter_run_with<'a, T: ReconSample>(
    backend: SimdBackend,
    bounds: &LoopRestorationPlaneBounds,
    run: &GdfRunConfig,
    separate_cdef: Option<(&'a [T], usize)>,
    output: &mut [T],
    scratch: &mut GdfTileScratch,
    external_row: impl Fn(LoopRestorationSource, usize) -> Option<&'a [T]>,
) -> bool {
    run_tile_rows(
        backend,
        (bounds, run),
        separate_cdef,
        output,
        scratch,
        external_row,
        |src, cfg, out, cs| {
            let mut dst = GdfOut::of(out)?;
            filter_tile(backend, src, cfg, &mut dst, cs)
        },
    )
}

impl GdfTileScratch {
    /// Writes the unscaled signed GDF errors for a run of post-CDEF samples.
    /// Uses `run.base_stride` for `errors` and ignores the pixel scale and clamp.
    pub fn collect_errors<'a, T: ReconSample>(
        &mut self,
        backend: SimdBackend,
        bounds: &LoopRestorationPlaneBounds,
        run: &GdfRunConfig,
        cdef: (&'a [T], usize),
        errors: &mut [i16],
        external_row: impl Fn(LoopRestorationSource, usize) -> Option<&'a [T]>,
    ) -> bool {
        let raw = GdfRunConfig {
            pix_scale: 1 << (12 - run.bit_depth.bits()),
            max_sample: 255,
            ..*run
        };
        run_tile_rows(
            backend,
            (bounds, &raw),
            Some(cdef),
            &mut [],
            self,
            external_row,
            |src, cfg, _, cs| {
                splot_core::with_simd!(backend, simd => {
                    filter_run_with(simd, TARGET_ROWS, src, cfg, TileOutput::Errors(errors), cs)
                })
            },
        )
    }
}

fn run_tile_rows<'a, T: ReconSample, F>(
    backend: SimdBackend,
    (bounds, run): (&LoopRestorationPlaneBounds, &GdfRunConfig),
    separate_cdef: Option<(&'a [T], usize)>,
    output: &mut [T],
    scratch: &mut GdfTileScratch,
    external_row: impl Fn(LoopRestorationSource, usize) -> Option<&'a [T]>,
    mut filter: F,
) -> bool
where
    F: FnMut(&[u16], (&GdfRunConfig, &RunParams), &mut [T], &mut ClassScratch) -> Option<()>,
{
    (|| -> Option<()> {
        const SIMD_ALIGN: usize = 32;
        const ALIGN_PADDING: usize = SIMD_ALIGN / size_of::<u16>() - 1;
        const _: () = assert!((TILE_STRIDE * size_of::<u16>()).is_multiple_of(SIMD_ALIGN));
        run.height.checked_mul(run.base_stride)?;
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
                return Some(GdfRowSource::InRun(at.y - run.y));
            }
            Some(GdfRowSource::External(
                external_row(at.source, at.y).filter(|r| r.len() == run.frame_width)?,
            ))
        };
        let (a, b) = (
            bounds.sample(left as isize, y0_i),
            bounds.sample(left as isize, end_y.saturating_sub(1) as isize),
        );
        if run.height == 0
            || (a.source, a.y) != (LoopRestorationSource::CdefFrame, run.y)
            || (b.source, b.y) != (LoopRestorationSource::CdefFrame, end_y - 1)
        {
            return None;
        }
        let mut fringes = [const { GdfRowSource::RepeatPrev }; 2 * TAP_REACH];
        let mut prev = None;
        for (t, slot) in fringes[..TAP_REACH].iter_mut().enumerate() {
            *slot = resolve(origin_y + t as isize, &mut prev)?;
        }
        prev = Some((LoopRestorationSource::CdefFrame, end_y - 1));
        for (b, slot) in fringes[TAP_REACH..].iter_mut().enumerate() {
            *slot = resolve(end_y as isize + b as isize, &mut prev)?;
        }

        let tiles = run.width.div_ceil(TILE_COLS);
        let ahead = usize::from(separate_cdef.is_none());
        let (buffers, tile_w) = ((1 + ahead).min(tiles), TILE_COLS.min(run.width));
        let grads = tile_w.div_ceil(16) + 1;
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
            Some((k, p)) if *k == key => &*p,
            _ if run.pix_scale <= 0 => return None,
            slot => {
                error_table(run)?;
                &slot.insert((key, RunParams::new(run))).1
            }
        };
        let cs = &mut scratch.class_scratch;
        let buffer = |i: usize| i % buffers * area..(i % buffers + 1) * area;
        for index in 0..tiles {
            let first = if index == 0 { 0 } else { index + ahead };
            for staged in first..=(index + ahead).min(tiles - 1) {
                let buf = source.get_mut(buffer(staged))?;
                fill_tile(
                    backend,
                    buf,
                    staged,
                    (left, right),
                    run,
                    &fringes,
                    separate_cdef.unwrap_or((&*output, run.base_stride)),
                )?;
            }
            let tile = GdfRunConfig {
                x: run.x + index * TILE_COLS,
                width: TILE_COLS.min(run.width - index * TILE_COLS),
                ..*run
            };
            let samples = source.get(buffer(index))?;
            filter(samples, (&tile, params), output, cs)?;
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
    fringes: &[GdfRowSource<'_, S>; 2 * TAP_REACH],
    (cdef, stride): (&[S], usize),
) -> Option<()> {
    let skipped = tile.checked_mul(TILE_COLS)?;
    let cols = block.width.saturating_sub(skipped).min(TILE_COLS);
    let (height, width) = (
        block.height.checked_add(2 * TAP_REACH)?,
        cols + 2 * TAP_REACH,
    );
    let padded_width = cols.next_multiple_of(16) + 2 * TAP_REACH;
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
        || TILE_STRIDE < padded_width
        || samples.len() < (height - 1) * TILE_STRIDE + padded_width
    {
        return None;
    }
    if width != padded_width {
        for row in samples[padded_width - 16..]
            .chunks_mut(TILE_STRIDE)
            .take(height)
        {
            row[..16].fill(0);
        }
    }
    let shift = u32::from(10 - block.bit_depth.bits().min(10));
    splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        let copy_row = {
            #[inline(always)]
            |samples: &mut [u16], row: usize, src: &[S]| -> Option<()> {
                let start = row * TILE_STRIDE;
                let active = samples.get_mut(start..start + width)?;
                let (pads, rest) = active.split_at_mut(pre);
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
                        samples.copy_within(start - TILE_STRIDE..start - TILE_STRIDE + padded_width, start); // splot-copy-ok: repeat clamped vertical boundary row inside 256-col GDF tile scratch
                        return Some(());
                    }
                    GdfRowSource::External(slice) => slice,
                    GdfRowSource::InRun(run_row) => {
                        let off = run_row.checked_mul(stride)?;
                        cdef.get(off..off.checked_add(block.frame_width)?)?
                    }
                };
                copy_row(samples, row, row_samples.get(mid_start..mid_start + mid)?)
            }
        };
        for (r, kind) in fringes[..TAP_REACH].iter().enumerate() {
            copy_src(samples, r, kind)?;
        }
        if mid_start + mid > stride {
            return None;
        }
        let need = (block.height - 1).checked_mul(stride)?.checked_add(mid_start + mid)?;
        let win = cdef.get(mid_start..need)?;
        for r in 0..block.height {
            copy_row(samples, TAP_REACH + r, &win[r * stride..r * stride + mid])?;
        }
        for (b, kind) in fringes[TAP_REACH..].iter().enumerate() {
            copy_src(samples, TAP_REACH + block.height + b, kind)?;
        }
        Some(())
    }))
}

struct TiledWindow<'a, const N: usize = TILE_SPAN>(&'a [u16; N]);

impl<const N: usize> TiledWindow<'_, N> {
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
fn window_range<S: Simd>(
    simd: S,
    window: &TiledWindow<'_>,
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

const LINEAR_RANGE: u16 = 255;
const ROUGH: u16 = u16::MAX;

fn fill_error_table<S: Simd>(simd: S, block: &GdfRunConfig, table: &mut Vec<i8>) -> Option<()> {
    table.resize(1 << 16, 0);
    let src = error_table(block)?;
    let (chunks, tail) = src.as_chunks::<16>();
    let step = |errors: &[i8; 16], dst: &mut [i8; 16]| {
        let (low, high) = simd.widen_i8x16(i8x16::from_slice(simd, errors));
        let (low, high) = simd.split_i16x16(residuals(simd.combine_i16x8(low, high), block));
        simd.saturating_narrow_i16x8(low, high).store_slice(dst);
    };
    for (entries, errors) in table.as_chunks_mut::<16>().0.iter_mut().zip(chunks) {
        step(errors, entries);
    }
    if !tail.is_empty() {
        let (mut pad, mut out) = ([0i8; 16], [0i8; 16]);
        pad[..tail.len()].copy_from_slice(tail); // splot-copy-ok: pad 8-byte GDF inter tail for SIMD widening
        step(&pad, &mut out);
        table[chunks.len() * 16..src.len()].copy_from_slice(&out[..tail.len()]); // splot-copy-ok: store 8-byte GDF inter tail
    }
    Some(())
}

fn error_table(block: &GdfRunConfig) -> Option<&'static [i8]> {
    let t = gdf_tables();
    if block.ref_dst_idx == GDF_INTRA_REF_DST {
        t.intra_err.get(block.qp_idx).map(<[i8; 4096]>::as_slice)
    } else {
        t.inter_err
            .get(block.ref_dst_idx - 1)?
            .get(block.qp_idx)
            .map(<[i8; 1000]>::as_slice)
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
                GDF_INTRA_ERROR[q][pos]
            } else {
                GDF_INTER_ERROR[r - 1][q][pos]
            };
            if error != 0 {
                let (a, b, c) = (
                    ranges[0][pos / radix / radix],
                    ranges[1][pos / radix % radix],
                    ranges[2][pos % radix],
                );
                let needed = if a > b { a } else { b };
                let needed = if needed > c { needed } else { c };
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
            if limits[j - 1] > limits[j] {
                limits[j - 1] = limits[j];
            }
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
    #[cfg(target_arch = "aarch64")]
    neon: neon::LaneParams,
    bias: [i32; 3],
    scale: i16,
    #[cfg(any(not(target_arch = "aarch64"), test))]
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
        let scale: i16 = if block.ref_dst_idx == GDF_INTRA_REF_DST {
            8
        } else {
            5
        };
        let bias = GDF_BIAS[block.ref_dst_idx][block.qp_idx];
        let (zero_range, zero_gradient) = zero_limits(block);
        Self {
            #[cfg(target_arch = "aarch64")]
            neon: neon::LaneParams::new(block, scale),
            bias,
            scale,
            #[cfg(any(not(target_arch = "aarch64"), test))]
            slot: inlane::SlotParams::new(block, scale),
            zero_range,
            zero_gradient,
        }
    }
}

trait RowPairs<S: Simd>: Copy {
    #[cfg(test)]
    fn registration(
        self,
        isa: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>);

    fn rows(
        self,
        simd: S,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<S>,
        block_params: (&GdfRunConfig, &GdfSymParams),
    );
}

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

#[inline(always)]
fn apply_residuals<S: Simd, O: IntraLaneSample>(
    simd: S,
    residual: i16x16<S>,
    output: &mut [O; 16],
    block: &GdfRunConfig,
) {
    let base = O::load16(simd, output).bitcast::<i16x16<S>>();
    let filtered = (base + residual)
        .max(i16x16::splat(simd, 0))
        .min(i16x16::splat(simd, block.max_sample as i16));
    O::store16(simd, filtered.bitcast(), output);
}

#[inline(always)]
fn add_residuals<S: Simd, O: IntraLaneSample>(
    simd: S,
    residuals: &[i8],
    output: &mut [O],
    block: &GdfRunConfig,
) {
    if let Some(output) = O::u8_slice_mut(output) {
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
    } else {
        let (residuals, _) = residuals.as_chunks::<16>();
        let (output, _) = output.as_chunks_mut::<16>();
        for (residuals, output) in residuals.iter().zip(output) {
            let (low, high) = simd.widen_i8x16(i8x16::from_slice(simd, residuals));
            apply_residuals(simd, simd.combine_i16x8(low, high), output, block);
        }
    }
}

struct ErrorRows<'a>([&'a mut [i8; 16]; 2], &'a [i8; 1 << 16]);

impl ErrorRows<'_> {
    #[cfg(any(not(target_arch = "aarch64"), test))]
    #[inline(always)]
    fn row(&mut self, row: usize, pos: &[u16; 16], _block: &GdfRunConfig) {
        if let Some(errors) = self.0.get_mut(row) {
            for (error, &pos) in errors.iter_mut().zip(pos) {
                *error = self.1[usize::from(pos)];
            }
        }
    }

    #[inline(always)]
    fn keep<S: Simd>(&mut self, simd: S) {
        for errors in &mut self.0 {
            i8x16::splat(simd, 0).store_slice(&mut errors[..]);
        }
    }
}

#[cfg(target_arch = "aarch64")]
const TARGET_ROWS: neon::NativeRough = neon::NativeRough;
#[cfg(not(target_arch = "aarch64"))]
const TARGET_ROWS: inlane::InLane<true> = inlane::InLane;

#[inline(always)]
fn copy_shifted_with<S: Simd, T: IntraLaneSample>(simd: S, src: &[T], dst: &mut [u16], shift: u32) {
    let len = src.len().min(dst.len());
    let chunk = |samples: &[T; 16], out: &mut [u16; 16]| {
        (T::load16(simd, samples) << shift).store_array(out);
    };
    let (src, dst) = (&src[..len], &mut dst[..len]);
    if let Some(last) = src.last_chunk() {
        let (body, rem) = src.as_chunks::<16>();
        for (samples, out) in body.iter().zip(dst.as_chunks_mut::<16>().0) {
            chunk(samples, out);
        }
        if !rem.is_empty()
            && let Some(out) = dst.last_chunk_mut()
        {
            chunk(last, out);
        }
    } else if let (Some(first), Some(last)) = (src.first_chunk::<8>(), src.last_chunk::<8>()) {
        (T::load8(simd, first) << shift).store_slice(&mut dst[..8]);
        (T::load8(simd, last) << shift).store_slice(&mut dst[len - 8..]);
    } else {
        let mut padded = [T::default(); 8];
        padded[..len].copy_from_slice(src); // splot-copy-ok: stage sub-8 sample tail
        let out = (T::load8(simd, &padded) << shift).to_array();
        dst.copy_from_slice(&out[..len]); // splot-copy-ok: store sub-8 sample tail
    }
}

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
fn pair_gradients<S: Simd>(
    simd: S,
    rows: &[[u16; TILE_STRIDE]; 4],
    chunk: usize,
) -> [i16x16<S>; 2] {
    const START: usize = TAP_REACH - 2;
    const _: () = assert!(START + TILE_COLS + 18 <= TILE_STRIDE);
    let start = START + 16 * chunk;
    let [a, b, c, d] = rows.each_ref().map(|row| {
        row.get(start..)
            .and_then(<[u16]>::first_chunk::<18>)
            .unwrap_or(&[0; 18])
    });
    let first = gradients(simd, [a, b, c]);
    let second = gradients(simd, [b, c, d]);
    splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |pair| {
            let d = 2 * pair;
            #[cfg(target_arch = "aarch64")]
            let (low, high) = (
                simd.pairwise_widening_add_u16x16((first[d] + second[d]).bitcast())
                    .bitcast::<i32x8<S>>(),
                simd.pairwise_widening_add_u16x16((first[d + 1] + second[d + 1]).bitcast())
                    .bitcast::<i32x8<S>>(),
            );
            #[cfg(not(target_arch = "aarch64"))]
            let (low, high) = (
                (first[d] + second[d]).pairwise_dot_product(1),
                (first[d + 1] + second[d + 1]).pairwise_dot_product(1),
            );
            #[cfg(target_endian = "big")]
            let (low, high) = (high, low);
            ((low & 0xffff) | (high << 16)).bitcast()
        },
    )
}

#[inline(never)]
fn classify_tiled_gradient_row<S: Simd>(
    simd: S,
    rows: &[[u16; TILE_STRIDE]; 4],
    grads: &mut [GradChunk],
    classes: &mut [[i32; 8]],
    tables: &[[i16; 16]; 4],
) -> Option<()> {
    if classes.len() > TILE_COLS / 16 {
        return None;
    }
    splot_core::in_scope!(simd, {
        let scan = {
            #[inline(always)]
            |chunk: usize, state: &mut GradChunk| {
                let grad = pair_gradients(simd, rows, chunk);
                let sum = splot_core::simd::lanes_from_fn(
                    #[inline(always)]
                    |d| grad[d] + i16x16::from_slice(simd, &state.0[d]),
                );
                state.0 = grad.map(SimdBase::to_array);
                sum
            }
        };
        let (first, grads) = grads.split_first_mut()?;
        let mut sum = scan(0, first);
        for (i, (classes, grad)) in classes.iter_mut().zip(grads).enumerate() {
            let next = scan(i + 1, grad);
            *classes = classify_chunk(simd, sum, next, tables).to_array();
            sum = next;
        }
        Some(())
    })
}

#[inline(always)]
fn classify_chunk<S: Simd>(
    simd: S,
    sums: [i16x16<S>; 2],
    next: [i16x16<S>; 2],
    tables: &[[i16; 16]; 4],
) -> i32x8<S> {
    let pair = |d: usize| {
        splot_core::in_scope!(simd, {
            let strengths = sums[d] + simd.slide_i16x16::<2>(sums[d], next[d]);
            let packed = strengths >> 4;
            let clipped = packed.min(i16x16::from_slice(simd, &tables[2 * d]));
            #[cfg(target_arch = "aarch64")]
            {
                let (s0, s1) = strengths.split();
                let (evens, odds) = (s0.unzip_low(s1), s0.unzip_high(s1));
                let (flag_lo, flag_hi) = evens
                    .simd_le(odds)
                    .select(
                        fearless_simd::i16x8::splat(simd, 1 << d),
                        fearless_simd::i16x8::splat(simd, 0),
                    )
                    .widen();
                let index = flag_lo.combine(flag_hi);
                let (c0, c1) = clipped.split();
                let (ce, co) = (c0.unzip_low(c1), c0.unzip_high(c1));
                let (e_lo, e_hi) =
                    ce.widening_mul(fearless_simd::i16x8::splat(simd, tables[2 * d + 1][0]));
                let (o_lo, o_hi) =
                    co.widening_mul(fearless_simd::i16x8::splat(simd, tables[2 * d + 1][1]));
                (index, (e_lo + o_lo).combine(e_hi + o_hi))
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                let signs = i16x16::splat(simd, 1).zip_low(i16x16::splat(simd, -1));
                let cmp = strengths.pairwise_dot_product(signs);
                let index = cmp
                    .simd_le(0)
                    .select(i32x8::splat(simd, 1 << d), i32x8::splat(simd, 0));
                (
                    index,
                    simd.pairwise_dot_product_i16x16(
                        clipped,
                        i16x16::from_slice(simd, &tables[2 * d + 1]),
                    ),
                )
            }
        })
    };
    let (first, bias0) = pair(0);
    let (second, bias1) = pair(1);
    let index = first | second;
    ((bias0 + bias1) << 2) | index
}

fn class_tables(block: &GdfRunConfig) -> [[i16; 16]; 4] {
    let t = gdf_tables();
    let alpha = &t.alpha[block.ref_dst_idx][block.qp_idx][GDF_COORDS.len()..];
    let weight = &t.weight[block.ref_dst_idx][block.qp_idx][2][GDF_COORDS.len()..];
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
fn filter_tile(
    backend: SimdBackend,
    source: &[u16],
    run: (&GdfRunConfig, &RunParams),
    output: &mut GdfOut<'_>,
    scratch: &mut ClassScratch,
) -> Option<()> {
    splot_core::with_simd!(backend, simd => filter_run_with(
        simd, TARGET_ROWS, source, run, TileOutput::Samples(output), scratch,
    ))
}

enum TileOutput<'a, 'b> {
    Samples(&'a mut GdfOut<'b>),
    Errors(&'a mut [i16]),
}

#[inline(always)]
fn filter_run_with<S: Simd, P: RowPairs<S>>(
    simd: S,
    pairs: P,
    source: &[u16],
    (block, params): (&GdfRunConfig, &RunParams),
    mut output: TileOutput<'_, '_>,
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
    let grads = scratch.grads.get_mut(..run.div_ceil(16) + 1)?;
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
        fill_error_table(simd, block, &mut scratch.table)?;
        scratch.table_key = Some(key);
    }
    let table = scratch.table.first_chunk()?;
    let rows = source.get(TAP_REACH - 2..)?.first_chunk()?;
    for (i, out) in grads.iter_mut().enumerate() {
        out.0 = pair_gradients(simd, rows, i).map(SimdBase::to_array);
    }
    let chunk_classes = scratch.classes.get_mut(..run.div_ceil(16))?;
    let full = run / 16 * 16;
    for (row_pair, rows) in source.array_windows::<WINDOW_ROWS>().step_by(2).enumerate() {
        classify_tiled_gradient_row(
            simd,
            rows[TAP_REACH..].first_chunk()?,
            grads,
            chunk_classes,
            &params.classes,
        )?;
        let windows = rows.as_flattened().array_windows::<TILE_SPAN>().step_by(16);
        let errors = top_errors[..error_row]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(bottom_errors[..error_row].as_chunks_mut::<16>().0);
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
        match &mut output {
            TileOutput::Samples(output) => {
                let errs = [&top_errors[..run], &bottom_errors[..run]];
                match output {
                    GdfOut::U8(o) => apply_pair(simd, o, start, (run, full), errs, block)?,
                    GdfOut::U16(o) => apply_pair(simd, o, start, (run, full), errs, block)?,
                }
            }
            TileOutput::Errors(out) => {
                store_errors(simd, out, start, block, [top_errors, bottom_errors])?;
            }
        }
    }
    Some(())
}

#[inline(always)]
fn store_errors<S: Simd>(
    simd: S,
    out: &mut [i16],
    start: usize,
    block: &GdfRunConfig,
    errors: [&[i8]; 2],
) -> Option<()> {
    let rows = output_pair(out, start, block.base_stride, block.width)?;
    for (out, err) in rows.into_iter().zip(errors) {
        let mut wide = err.as_chunks::<16>().0.iter().map(|bytes| {
            let (lo, hi) = simd.widen_i8x16(i8x16::load_array_ref(simd, bytes));
            simd.combine_i16x8(lo, hi)
        });
        let (whole, rest) = out.as_chunks_mut::<16>();
        for (dst, values) in whole.iter_mut().zip(&mut wide) {
            values.store_array(dst);
        }
        if !rest.is_empty() {
            rest.copy_from_slice(&wide.next()?.to_array()[..rest.len()]); // splot-copy-ok: signed GDF tail
        }
    }
    Some(())
}

/// Pack both ends of a short row before writing either one. Overlapping lanes must receive the residual only once.
#[inline(always)]
fn add_ends<S: Simd, O: IntraLaneSample, const N: usize>(
    simd: S,
    rows: [&mut [O]; 2],
    errors: [&[i8]; 2],
    max: u16,
) -> Option<()> {
    for (out, err) in rows.into_iter().zip(errors) {
        let mut tile = [O::default(); 16];
        let mut delta = [0i8; 16];
        *tile.first_chunk_mut::<N>()? = *out.first_chunk()?;
        *tile[8..].first_chunk_mut::<N>()? = *out.last_chunk()?;
        *delta.first_chunk_mut::<N>()? = *err.first_chunk()?;
        *delta[8..].first_chunk_mut::<N>()? = *err.last_chunk()?;
        let (a, b) = simd.widen_i8x16(i8x16::from_slice(simd, &delta));
        let biased = (O::load16(simd, &tile) ^ 0x8000).bitcast::<i16x16<S>>();
        let next = biased
            .saturating_add(simd.combine_i16x8(a, b))
            .bitcast::<u16x16<S>>()
            ^ 0x8000;
        O::store16(simd, next.min(u16x16::splat(simd, max)), &mut tile);
        *out.first_chunk_mut::<N>()? = *tile.first_chunk()?;
        *out.last_chunk_mut::<N>()? = *tile[8..].first_chunk()?;
    }
    Some(())
}

#[inline(always)]
fn output_pair<T>(
    out: &mut [T],
    start: usize,
    stride: usize,
    width: usize,
) -> Option<[&mut [T]; 2]> {
    let (top, bot) = out.get_mut(start..)?.split_at_mut_checked(stride)?;
    Some([top.get_mut(..width)?, bot.get_mut(..width)?])
}

#[inline]
fn apply_pair<S: Simd, O: IntraLaneSample>(
    simd: S,
    out: &mut [O],
    start: usize,
    (run, full): (usize, usize),
    errs: [&[i8]; 2],
    block: &GdfRunConfig,
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let mut rows = output_pair(out, start, block.base_stride, run)?;
        for (row, err) in rows.iter_mut().zip(errs) {
            add_residuals(simd, err, row, block);
        }
        if full < run {
            let max = i32::from(O::MAX_VALUE).clamp(0, block.max_sample) as u16;
            let ends = rows.map(|row| &mut row[full..]);
            let errors = errs.map(|err| &err[full..]);
            match run - full {
                2 => add_ends::<S, O, 2>(simd, ends, errors, max)?,
                4 | 6 => add_ends::<S, O, 4>(simd, ends, errors, max)?,
                _ => add_ends::<S, O, 8>(simd, ends, errors, max)?,
            }
        }
        Some(())
    })
}

#[cfg(test)]
#[path = "gdf_filter/wide_tests.rs"]
mod wide_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoopRestorationSourceBounds, PlaneId};

    fn check_run<T: ReconSample>(
        backend: SimdBackend,
        (bounds, run, separate): (&LoopRestorationPlaneBounds, &GdfRunConfig, bool),
        (deb, cdf, base): (&[T], &[T], &[T]),
        (want, signed): (&[u16], &[i16]),
        scratch: &mut GdfTileScratch,
    ) {
        let mut got = base.to_vec(); // splot-copy-ok: test output buffer
        let w = run.width;
        let sep = separate.then_some((&cdf[2 * w..(2 + run.height) * w], w));
        let row = |src, r: usize| {
            match src {
                LoopRestorationSource::CurrFrame => deb,
                LoopRestorationSource::CdefFrame => cdf,
            }
            .get(r * w..(r + 1) * w)
        };
        assert!(gdf_filter_run_with(
            backend, bounds, run, sep, &mut got, scratch, row
        ));
        let stride = w + 3;
        let mut delta = vec![i16::MIN; stride * run.height];
        let x = if w >= 8 && run.pix_scale > 2 { 2 } else { 0 };
        let end = w - x;
        let padded = GdfRunConfig {
            x,
            width: end - x,
            base_stride: stride,
            ..*run
        };
        let cdef = (&cdf[2 * w..], w);
        assert!(scratch.collect_errors(backend, bounds, &padded, cdef, &mut delta, row));
        for (out, want) in delta.chunks_exact(stride).zip(signed.chunks_exact(w)) {
            assert_eq!(&out[x..end], &want[x..end]);
            assert!(out[..x].iter().chain(&out[end..]).all(|&v| v == i16::MIN));
        }
        assert!(got.iter().map(|v| v.to_u16()).eq(want.iter().copied()));
    }

    #[test]
    fn gdf_run_matches_scalar_oracle_across_lane_and_tile_boundaries() {
        let backend = crate::test_backend();
        let floor = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Sse2)
            .ok()
            .filter(|&floor| floor != backend);
        let mut seed = 0x1234_5678u64;
        let mut scratch = GdfTileScratch::default();
        let mk_bounds = |lx0, lx1, ly1, sy0, sy1| {
            LoopRestorationPlaneBounds::new(
                PlaneId::Y,
                &LoopRestorationSourceBounds {
                    luma_start_x: lx0,
                    luma_end_x: lx1,
                    luma_start_y: 0,
                    luma_end_y: ly1,
                    luma_stripe_start_y: sy0,
                    luma_stripe_end_y: sy1,
                    subsampling_x: 0,
                    subsampling_y: 0,
                },
            )
            .unwrap()
        };
        let cases = [
            (BitDepth::Eight, 1),
            (BitDepth::Eight, 4),
            (BitDepth::Ten, 2),
            (BitDepth::Ten, 3),
        ];
        for (table, (bit_depth, pix_scale)) in (0..36).flat_map(|i| cases.map(|case| (i, case))) {
            let ((ref_dst_idx, qp_idx), max_s, shift) = (
                (table / 6, table % 6),
                bit_depth.max_sample(),
                10 - bit_depth.bits(),
            );
            let levels = [max_s, 32 >> shift, 255 >> shift, 256 >> shift, 260 >> shift];
            for width in [2, 4, 6, 8, 10, 12, 14, 16, 20, 30, 34, 256, 274] {
                let (height, separate) = match width {
                    2 | 256 => (2, true),
                    34 => (6, true),
                    _ => (4, !matches!(width, 12 | 16 | 30 | 274)),
                };
                let bounds = mk_bounds(0, width - 1, height + 3, 2, height + 1);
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
                for pat in 0..8 {
                    let mut make = || -> Vec<u16> {
                        (0..width * (height + 4))
                            .map(|idx| match pat {
                                0 => 0,
                                1 => max_s,
                                2..=6 => [0, levels[pat - 2]][idx & 1],
                                _ => (crate::lcg_next(&mut seed) % (u64::from(max_s) + 1)) as u16,
                            })
                            .collect()
                    };
                    let (deblocked, cdef) = (make(), make());
                    let sep = separate.then(&mut make);
                    let base =
                        sep.as_deref().unwrap_or(&cdef)[2 * width..(2 + height) * width].to_vec(); // splot-copy-ok: test baseline slice
                    let sample = |px: isize, py: isize| -> i32 {
                        let at = bounds.sample(px, py);
                        let plane = match at.source {
                            LoopRestorationSource::CurrFrame => &deblocked,
                            LoopRestorationSource::CdefFrame => &cdef,
                        };
                        i32::from(plane[at.y * width + at.x]) << shift
                    };
                    let raw = GdfRunConfig {
                        pix_scale: 1 << (12 - bit_depth.bits()),
                        max_sample: 255,
                        ..run
                    };
                    let mut signed = vec![0i16; base.len()];
                    let mut want = base.clone();
                    for by in (0..height).step_by(2) {
                        for bx in (0..width).step_by(2) {
                            let cls =
                                wide_tests::scalar_class(&run, (run.x + bx, run.y + by), &sample);
                            for (ry, rx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                                let idx = (by + ry) * width + bx + rx;
                                let pos = (run.x + bx + rx, run.y + by + ry);
                                want[idx] =
                                    wide_tests::scalar_eval(&run, pos, cls, want[idx], &sample);
                                signed[idx] = wide_tests::scalar_eval(&raw, pos, cls, 128, &sample)
                                    as i16
                                    - 128;
                            }
                        }
                    }
                    let cfg = (&bounds, &run, separate);
                    let expected = (&want[..], &signed[..]);
                    let inputs = (&deblocked[..], &cdef[..], &base[..]);
                    for be in core::iter::once(backend).chain(floor) {
                        check_run(be, cfg, inputs, expected, &mut scratch);
                        if bit_depth == BitDepth::Eight {
                            let [a, b, c] = [inputs.0, inputs.1, inputs.2]
                                .map(|s| s.iter().map(|&v| v as u8).collect::<Vec<_>>());
                            check_run(be, cfg, (&a, &b, &c), expected, &mut scratch);
                        }
                    }
                    if bit_depth == BitDepth::Eight && !separate && pat == 0 && width == 16 {
                        let bad_run = GdfRunConfig {
                            x: 6,
                            y: 1,
                            width: 2,
                            height: 2,
                            frame_width: 16,
                            ..run
                        };
                        for (stripe, stride) in [((1, 2), 7), ((1, 1), 16), ((2, 2), 16)] {
                            let bad_bounds = mk_bounds(6, 7, 3, stripe.0, stripe.1);
                            let bad_run = GdfRunConfig {
                                base_stride: stride,
                                ..bad_run
                            };
                            assert!(!gdf_filter_run_with(
                                backend,
                                &bad_bounds,
                                &bad_run,
                                None,
                                &mut [0u16; 48],
                                &mut scratch,
                                |_, _| Some(&deblocked[..16]),
                            ));
                        }
                    }
                }
            }
        }
    }
}
