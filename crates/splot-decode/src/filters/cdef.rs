// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_recon::{
    CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_PAIR_OUTPUT, CDEF_PAIR_STRIDE, CDEF_SEGMENT_BLOCKS,
    CDEF_UNAVAILABLE, CDEF_UV_DIR, CdefBlockFilter, CdefLumaSegment, CdefPairSegment,
    CdefSegmentBlock, CdefStrengths, CdefUnitFilters, ReconSample, cdef_direction_padded_with,
    cdef_filter_block_boundary_to_valid_stride_with, cdef_filter_block_chroma_pair_with,
    cdef_filter_block_interior_to_valid_stride_with, cdef_filter_segment_with,
    cdef_gather_chroma_pair_with, cdef_gather_interior_rows, cdef_publish_chroma_pair_with,
    cdef_row_holds_value_with, cdef_window_flat_with,
};

const MI_SIZE: usize = 4;
const MI_SIZE_LOG2: u32 = 2;
const CDEF_UNIT_MI: usize = 16;
const STEP4: usize = 2;
const CHROMA_PAIR_SIDE: usize = 4;
const SEGMENT_MI: usize = STEP4 * CDEF_SEGMENT_BLOCKS;
const CDEF_TAP_REACH: usize = 2;

/// Immutable strided view over rows `origin_y..origin_y + rows` of one plane.
#[derive(Clone, Copy)]
pub(crate) struct PlaneStrip<'a, T> {
    pub(crate) samples: &'a [T],
    pub(crate) width: usize,
    pub(crate) stride: usize,
    pub(crate) frame_height: usize,
    pub(crate) origin_y: usize,
    pub(crate) rows: usize,
}

#[inline]
fn strip_row_range(
    (origin_y, rows, stride, width): (usize, usize, usize, usize),
    y: usize,
) -> Option<std::ops::Range<usize>> {
    let local = y.checked_sub(origin_y)?;
    let start = (local < rows).then(|| local.checked_mul(stride))??;
    Some(start..start.checked_add(width)?)
}

impl<'a, T> PlaneStrip<'a, T> {
    #[inline]
    pub(crate) const fn end_y(self) -> usize {
        self.origin_y + self.rows
    }

    #[inline]
    pub(crate) fn row(self, y: usize) -> Option<&'a [T]> {
        self.samples.get(strip_row_range(
            (self.origin_y, self.rows, self.stride, self.width),
            y,
        )?)
    }
}

/// Mutable strided view over rows `origin_y..origin_y + rows` of one plane.
pub(crate) struct PlaneStripMut<'a, T> {
    pub(crate) samples: &'a mut [T],
    pub(crate) width: usize,
    pub(crate) stride: usize,
    pub(crate) frame_height: usize,
    pub(crate) origin_y: usize,
    pub(crate) rows: usize,
}

impl<T> PlaneStripMut<'_, T> {
    #[inline]
    pub(crate) const fn end_y(&self) -> usize {
        self.origin_y + self.rows
    }

    #[inline]
    pub(crate) fn row_mut(&mut self, y: usize) -> Option<&mut [T]> {
        let g = (self.origin_y, self.rows, self.stride, self.width);
        self.samples.get_mut(strip_row_range(g, y)?)
    }

    #[expect(clippy::inline_always, reason = "called 3x per interior CDEF segment")]
    #[inline(always)]
    fn rows_from(&mut self, x: usize, y: usize, w: usize, h: usize) -> Option<(&mut [T], usize)> {
        if x.checked_add(w)? > self.width || y < self.origin_y || y.checked_add(h)? > self.end_y() {
            return None;
        }
        let start = (y - self.origin_y)
            .checked_mul(self.stride)?
            .checked_add(x)?;
        Some((self.samples.get_mut(start..)?, self.stride))
    }
}

/// Resolves the MI span of the tile containing `pos`.
pub(crate) fn tile_span(starts: Option<&[u32]>, pos: usize, frame_end: usize) -> (usize, usize) {
    let Some(starts) = starts else {
        return (0, frame_end);
    };
    starts
        .windows(2)
        .find_map(|w| {
            let (start, end) = (w[0] as usize, w[1] as usize);
            (start <= pos && pos < end).then_some((start, end.min(frame_end)))
        })
        .unwrap_or((0, frame_end))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CdefFrameParams {
    pub(crate) y_pri: i32,
    pub(crate) y_sec: i32,
    pub(crate) uv_pri: i32,
    pub(crate) uv_sec: i32,
    pub(crate) damping: i32,
}

pub(crate) fn cdef_frame_strengths(
    core: &FrameHeaderCore,
    strengths: &mut Vec<CdefFrameParams>,
) -> Option<()> {
    strengths.clear();
    let cdef = core.cdef_params.as_ref()?;
    if !cdef.cdef_frame_enable {
        return None;
    }
    let damping = i32::from(cdef.cdef_damping?);
    strengths.extend(cdef.strengths.as_slice().iter().map(|s| CdefFrameParams {
        y_pri: i32::from(s.y_pri_strength),
        y_sec: i32::from(s.y_sec_strength),
        uv_pri: i32::from(s.uv_pri_strength),
        uv_sec: i32::from(s.uv_sec_strength),
        damping,
    }));
    Some(())
}

pub const CDEF_UNIT_UNSET: u8 = u8::MAX;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CdefUnitGrid {
    rows: usize,
    cols: usize,
    values: Vec<u8>,
}

impl CdefUnitGrid {
    pub fn new(rows: usize, cols: usize, values: Vec<u8>) -> Result<Self, CdefError> {
        validate_grid_len(rows, cols, values.len())?;
        Ok(Self { rows, cols, values })
    }

    pub fn into_values(self) -> Vec<u8> {
        self.values
    }

    #[inline]
    fn strength_for_mi(&self, mi_row: usize, mi_col: usize) -> Result<Option<usize>, CdefError> {
        let (r, c) = (mi_row / CDEF_UNIT_MI, mi_col / CDEF_UNIT_MI);
        if r >= self.rows || c >= self.cols {
            return Ok(None);
        }
        let &v = self
            .values
            .get(r * self.cols + c)
            .ok_or(CdefError::Geometry)?;
        Ok((v != CDEF_UNIT_UNSET).then_some(usize::from(v)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CdefSkipGrid {
    rows: usize,
    cols: usize,
    skipped_8x8: Vec<u8>,
}

impl CdefSkipGrid {
    pub(crate) fn new(rows: usize, cols: usize, mut values: Vec<u8>) -> Result<Self, CdefError> {
        validate_grid_len(rows, cols, values.len())?;
        let blocks = cols.div_ceil(STEP4);
        for row in (0..rows).step_by(STEP4) {
            let (top, bot, dst) = (
                row * cols,
                (row + 1).min(rows - 1) * cols,
                row / STEP4 * blocks,
            );
            for b in 0..cols / STEP4 {
                let c = b * STEP4;
                let ok = values[top + c..top + c + STEP4] == [1, 1]
                    && values[bot + c..bot + c + STEP4] == [1, 1];
                values[dst + b] = u8::from(ok);
            }
            if !cols.is_multiple_of(STEP4) {
                let c = cols - 1;
                values[dst + c / STEP4] = u8::from(values[top + c] == 1 && values[bot + c] == 1);
            }
        }
        values.truncate(rows.div_ceil(STEP4) * blocks);
        Ok(Self {
            rows,
            cols,
            skipped_8x8: values,
        })
    }

    pub(crate) fn into_values(self) -> Vec<u8> {
        self.skipped_8x8
    }

    #[inline]
    fn segment_skipped(&self, mi_row: usize, mi_col: usize) -> Option<[bool; CDEF_SEGMENT_BLOCKS]> {
        (mi_col + SEGMENT_MI <= self.cols).then(|| {
            let start = mi_row / STEP4 * self.cols.div_ceil(STEP4) + mi_col / STEP4;
            self.skipped_8x8
                .get(start..)?
                .first_chunk::<CDEF_SEGMENT_BLOCKS>()
                .map(|b| b.map(|s| s != 0))
        })?
    }

    fn all_skipped_8x8(&self, mi_row: usize, mi_col: usize) -> Result<bool, CdefError> {
        self.skipped_8x8
            .get(mi_row / STEP4 * self.cols.div_ceil(STEP4) + mi_col / STEP4)
            .map(|&skipped| skipped != 0)
            .ok_or(CdefError::Geometry)
    }

    #[inline]
    fn unit_all_skipped(
        &self,
        r_start: usize,
        r_end: usize,
        c0: usize,
        c_end: usize,
    ) -> Result<bool, CdefError> {
        let cols = self.cols.div_ceil(STEP4);
        let (b0, b1) = (c0 / STEP4, c_end.div_ceil(STEP4));
        for r in (r_start..r_end).step_by(STEP4) {
            let row = r / STEP4 * cols;
            if self
                .skipped_8x8
                .get(row + b0..row + b1)
                .ok_or(CdefError::Geometry)?
                .contains(&0)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn fits(&self, mi_size: (usize, usize)) -> bool {
        (self.rows, self.cols) == mi_size
    }
}

fn validate_grid_len(rows: usize, cols: usize, len: usize) -> Result<(), CdefError> {
    (len == rows.checked_mul(cols).ok_or(CdefError::Geometry)?)
        .then_some(())
        .ok_or(CdefError::Geometry)
}

/// Reusable worker-local scratch for [`cdef_filter_range`].
pub(crate) struct CdefStripScratch {
    pad: [u16; CDEF_PADDED_AREA],
    luma: CdefLumaSegment,
    pair: CdefPairSegment,
}

impl Default for CdefStripScratch {
    fn default() -> Self {
        Self {
            pad: [0; CDEF_PADDED_AREA],
            luma: CdefLumaSegment::default(),
            pair: CdefPairSegment::default(),
        }
    }
}

/// Per-frame CDEF lookup context shared across strips of a stripe.
#[derive(Clone, Copy)]
pub(crate) struct CdefLookup<'a> {
    pub(crate) strengths: &'a [CdefFrameParams],
    pub(crate) grid: &'a CdefUnitGrid,
    pub(crate) tile_row_starts: Option<&'a [u32]>,
    pub(crate) tile_col_starts: Option<&'a [u32]>,
    pub(crate) skip_grid: Option<&'a CdefSkipGrid>,
    pub(crate) lossless_grid: Option<&'a crate::filters::lossless::LosslessBlockGrid>,
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    pub(crate) coeff_shift: u32,
    pub(crate) units: &'a [Option<CdefUnitFilters>; 8],
}

pub(crate) fn cdef_stripe_identity(
    strengths: Option<&[CdefFrameParams]>,
    grid: Option<&CdefUnitGrid>,
    skip_grid: Option<&CdefSkipGrid>,
    (mi_rows, mi_cols): (usize, usize),
    luma_rows: (usize, usize),
) -> [bool; 2] {
    let (Some(strengths), Some(grid)) = (strengths, grid) else {
        return [true; 2];
    };
    let r_start = luma_rows.0 / MI_SIZE;
    let r_end = luma_rows.1.div_ceil(MI_SIZE).min(mi_rows);
    if !r_start.is_multiple_of(STEP4)
        || skip_grid.is_some_and(|grid| !grid.fits((mi_rows, mi_cols)))
    {
        return [false; 2];
    }
    let unit = |unit_row: usize, unit_col: usize| -> Result<[bool; 2], CdefError> {
        let (r0, c0) = (unit_row * CDEF_UNIT_MI, unit_col * CDEF_UNIT_MI);
        let Some(index) = grid.strength_for_mi(r0, c0)? else {
            return Ok([true; 2]);
        };
        let params = strengths.get(index).ok_or(CdefError::Geometry)?;
        let zero = [
            params.y_pri == 0 && params.y_sec == 0,
            params.uv_pri == 0 && params.uv_sec == 0,
        ];
        let Some(skip_grid) = skip_grid.filter(|_| zero != [true; 2]) else {
            return Ok(zero);
        };
        let all_skip = skip_grid.unit_all_skipped(
            r0.max(r_start),
            (r0 + CDEF_UNIT_MI).min(r_end),
            c0,
            (c0 + CDEF_UNIT_MI).min(mi_cols),
        )?;
        Ok(if all_skip { [true; 2] } else { zero })
    };
    let floor = [
        strengths.iter().all(|p| p.y_pri == 0 && p.y_sec == 0),
        strengths.iter().all(|p| p.uv_pri == 0 && p.uv_sec == 0),
    ];
    if floor == [true; 2] {
        return floor;
    }
    let mut identity = [true; 2];
    for unit_row in r_start / CDEF_UNIT_MI..r_end.div_ceil(CDEF_UNIT_MI) {
        for unit_col in 0..mi_cols.div_ceil(CDEF_UNIT_MI) {
            let [luma, chroma] = unit(unit_row, unit_col).unwrap_or([false; 2]);
            identity = [identity[0] && luma, identity[1] && chroma];
            if identity == floor {
                return identity;
            }
        }
    }
    identity
}

fn cdef_strengths(p: CdefFrameParams, coeff_shift: u32, (sx, sy): (usize, usize)) -> CdefStrengths {
    CdefStrengths {
        y_pri: p.y_pri,
        y_sec: p.y_sec,
        uv_pri: p.uv_pri,
        uv_sec: p.uv_sec,
        damping: p.damping,
        coeff_shift,
        uv_dir: CDEF_UV_DIR[sx][sy],
    }
}

pub(crate) fn cdef_units(
    strengths: &[CdefFrameParams],
    coeff_shift: u32,
    subsampling: (usize, usize),
) -> [Option<CdefUnitFilters>; 8] {
    core::array::from_fn(|i| {
        strengths
            .get(i)
            .map(|&p| CdefUnitFilters::new(&cdef_strengths(p, coeff_shift, subsampling)))
    })
}

impl CdefLookup<'_> {
    #[inline]
    fn block_planes(
        &self,
        r: usize,
        c: usize,
        has_chroma: bool,
    ) -> Result<Option<CdefSegmentBlock>, CdefError> {
        if let Some(skip_grid) = self.skip_grid
            && skip_grid.all_skipped_8x8(r, c)?
        {
            return Ok(None);
        }
        let (luma_lossless, chroma_lossless) = self.lossless_grid.map_or((false, false), |g| {
            (g.cdef_luma_lossless(r, c), g.cdef_chroma_lossless(r, c))
        });
        if luma_lossless && (!has_chroma || chroma_lossless) {
            return Ok(None);
        }
        Ok(Some(CdefSegmentBlock {
            luma: !luma_lossless,
            chroma: !chroma_lossless,
        }))
    }

    #[expect(clippy::inline_always, reason = "fast-path for interior CDEF segments")]
    #[inline(always)]
    fn segment_planes(
        &self,
        r: usize,
        c: usize,
        has_chroma: bool,
    ) -> Result<[CdefSegmentBlock; CDEF_SEGMENT_BLOCKS], CdefError> {
        if self.lossless_grid.is_none() {
            if self.skip_grid.is_none() {
                return Ok([CdefSegmentBlock {
                    luma: true,
                    chroma: true,
                }; CDEF_SEGMENT_BLOCKS]);
            }
            if let Some(sk) = self.skip_grid.and_then(|g| g.segment_skipped(r, c)) {
                return Ok(sk.map(|s| CdefSegmentBlock {
                    luma: !s,
                    chroma: !s,
                }));
            }
        }
        self.segment_planes_slow(r, c, has_chroma)
    }

    #[cold]
    #[inline(never)]
    fn segment_planes_slow(
        &self,
        r: usize,
        c: usize,
        has_chroma: bool,
    ) -> Result<[CdefSegmentBlock; CDEF_SEGMENT_BLOCKS], CdefError> {
        let mut blocks = [CdefSegmentBlock::default(); CDEF_SEGMENT_BLOCKS];
        for (block, planes) in blocks.iter_mut().enumerate() {
            if let Some(filtered) = self.block_planes(r, c + STEP4 * block, has_chroma)? {
                *planes = filtered;
            }
        }
        Ok(blocks)
    }
}

type SrcStrips<'a, T> = (
    PlaneStrip<'a, T>,
    Option<PlaneStrip<'a, T>>,
    Option<PlaneStrip<'a, T>>,
);

type DstStrips<'a, T> = (
    Option<PlaneStripMut<'a, T>>,
    Option<PlaneStripMut<'a, T>>,
    Option<PlaneStripMut<'a, T>>,
);

type DstStripRefs<'a, 'b, S> = (
    Option<&'b mut PlaneStripMut<'a, S>>,
    Option<&'b mut PlaneStripMut<'a, S>>,
    Option<&'b mut PlaneStripMut<'a, S>>,
);

type MiTileBounds = (usize, usize, (usize, usize), (usize, usize));

/// Filters MI rows `r_range` (in steps of 2 MI = 8 luma rows) in place into `dst`, reading
/// deblocked tap rows from `src`. Unfiltered, skipped, lossless, and flat blocks are left untouched.
pub(crate) fn cdef_filter_range<T: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    r_range: core::ops::Range<usize>,
    src: SrcStrips<'_, T>,
    (mut dst_y, mut dst_u, mut dst_v): DstStrips<'_, T>,
    scratch: &mut CdefStripScratch,
) -> Result<(), CdefError> {
    if lookup
        .skip_grid
        .is_some_and(|grid| !grid.fits((lookup.mi_rows, lookup.mi_cols)))
    {
        return Err(CdefError::Geometry);
    }
    let has_chroma = dst_u.is_some() && dst_v.is_some();
    for r in r_range.step_by(STEP4) {
        let row_span = tile_span(lookup.tile_row_starts, r, lookup.mi_rows);
        let mut col_span = (0, 0);
        let mut c = 0;
        while c < lookup.mi_cols {
            if c >= col_span.1 {
                col_span = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
            }
            let unit_end = (c / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI;
            let Some(strength_index) = lookup.grid.strength_for_mi(r, c)? else {
                c = unit_end;
                continue;
            };
            let params = lookup.strengths.get(strength_index).copied();
            if let Some(params) = params
                && unit_end <= lookup.mi_cols
                && flat_segment(
                    backend,
                    lookup,
                    params,
                    (r, c),
                    (row_span, col_span),
                    &src,
                    has_chroma,
                )
            {
                c = unit_end;
                continue;
            }
            while c < unit_end.min(lookup.mi_cols) {
                if c >= col_span.1 {
                    col_span = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
                }
                if c.is_multiple_of(SEGMENT_MI)
                    && let Some(params) = params
                    && cdef_segment(
                        backend,
                        lookup,
                        (params, strength_index),
                        (r, c),
                        (row_span, col_span),
                        scratch,
                        &src,
                        (dst_y.as_mut(), dst_u.as_mut(), dst_v.as_mut()),
                    )?
                {
                    c += SEGMENT_MI;
                    continue;
                }
                if let Some(planes) = lookup.block_planes(r, c, has_chroma)? {
                    let params = params.ok_or(CdefError::Geometry)?;
                    compute_cdef_block(
                        backend,
                        lookup,
                        (r, c, row_span, col_span),
                        params,
                        planes,
                        &mut scratch.pad,
                        &src,
                        (dst_y.as_mut(), dst_u.as_mut(), dst_v.as_mut()),
                    )?;
                }
                c += STEP4;
            }
        }
    }
    Ok(())
}

#[inline]
fn flat_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    params: CdefFrameParams,
    (r, c): (usize, usize),
    ((row_start, row_end), (col_start, col_end)): ((usize, usize), (usize, usize)),
    &(y_plane, u_plane, v_plane): &SrcStrips<'_, S>,
    has_chroma: bool,
) -> bool {
    let luma = params.y_pri != 0 || params.y_sec != 0;
    let chroma = if has_chroma && (params.uv_pri != 0 || params.uv_sec != 0) {
        u_plane.zip(v_plane)
    } else {
        None
    };
    if !luma && chroma.is_none() {
        return true;
    }
    if luma {
        let x = c * MI_SIZE;
        let Some(row) = y_plane.row(r * MI_SIZE) else {
            return false;
        };
        if let (Some(a), Some(b), Some(d)) = (row.get(x), row.get(x + 63), row.get(x + 32))
            && (a.to_u16() != b.to_u16() || a.to_u16() != d.to_u16())
        {
            return false;
        }
    }
    let start = (col_start * MI_SIZE, row_start * MI_SIZE);
    let end = (col_end * MI_SIZE, row_end * MI_SIZE);
    let origin = (c * MI_SIZE, r * MI_SIZE);
    if luma && !flat_window::<S, 64, 8>(backend, &y_plane, origin, start, end) {
        return false;
    }
    if let Some((u_plane, v_plane)) = chroma {
        if (lookup.sub_x, lookup.sub_y) != (1, 1) {
            return false;
        }
        let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
        let (orig, start_c, end_c) = (half(origin), half(start), half(end));
        if !flat_window::<S, 32, 4>(backend, &u_plane, orig, start_c, end_c)
            || !flat_window::<S, 32, 4>(backend, &v_plane, orig, start_c, end_c)
        {
            return false;
        }
    }
    true
}

fn reach_origin<S: ReconSample>(
    plane: &PlaneStrip<'_, S>,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    start: (usize, usize),
    end: (usize, usize),
) -> Option<(usize, usize)> {
    (x >= start.0 + CDEF_TAP_REACH
        && y >= start.1 + CDEF_TAP_REACH
        && y >= plane.origin_y + CDEF_TAP_REACH
        && x + w + CDEF_TAP_REACH <= end.0.min(plane.width)
        && y + h + CDEF_TAP_REACH <= end.1.min(plane.frame_height).min(plane.end_y()))
    .then(|| (x - CDEF_TAP_REACH, y - CDEF_TAP_REACH))
}

#[inline(never)]
fn flat_window<S: ReconSample, const W: usize, const H: usize>(
    backend: SimdBackend,
    plane: &PlaneStrip<'_, S>,
    origin: (usize, usize),
    start: (usize, usize),
    end: (usize, usize),
) -> bool {
    let width = W + 2 * CDEF_TAP_REACH;
    let Some((left, top)) = reach_origin(plane, origin, (W, H), start, end) else {
        return false;
    };
    let Some(window) = (top - plane.origin_y)
        .checked_mul(plane.stride)
        .and_then(|r| r.checked_add(left))
        .and_then(|first| {
            let len = (H + 2 * CDEF_TAP_REACH - 1)
                .checked_mul(plane.stride)?
                .checked_add(width)?;
            plane.samples.get(first..first.checked_add(len)?)
        })
    else {
        return false;
    };
    let Some(value) = window.first().map(|s| s.to_u16()) else {
        return false;
    };
    window.chunks(plane.stride).all(|row| {
        row.get(..width)
            .is_some_and(|s| cdef_row_holds_value_with(backend, s, value) == Some(true))
    })
}

#[expect(clippy::too_many_arguments)]
#[inline]
fn cdef_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    (params, strength_index): (CdefFrameParams, usize),
    (r, c): (usize, usize),
    (row_span, (col_start, col_end)): ((usize, usize), (usize, usize)),
    scratch: &mut CdefStripScratch,
    &(y_plane, u_plane, v_plane): &SrcStrips<'_, S>,
    (dst_y, dst_u, dst_v): DstStripRefs<'_, '_, S>,
) -> Result<bool, CdefError> {
    let luma_used = params.y_pri != 0 || params.y_sec != 0 || params.uv_pri != 0;
    let chroma_used =
        (params.uv_pri != 0 || params.uv_sec != 0) && dst_u.is_some() && dst_v.is_some();
    if S::u16_slice(y_plane.samples).is_none() && S::u8_slice(y_plane.samples).is_none() {
        return Ok(false);
    }
    let start = (col_start * MI_SIZE, row_span.0 * MI_SIZE);
    let end = (col_end * MI_SIZE, row_span.1 * MI_SIZE);
    let origin = (c * MI_SIZE, r * MI_SIZE);
    if dst_y
        .as_ref()
        .is_some_and(|d| origin.1 < d.origin_y || origin.1 + 8 > d.end_y())
        || (chroma_used
            && dst_u
                .as_ref()
                .is_some_and(|d| (origin.1 >> 1) < d.origin_y || (origin.1 >> 1) + 4 > d.end_y()))
    {
        return Ok(false);
    }
    let width = 8 * CDEF_SEGMENT_BLOCKS;
    let Some((left, top)) = reach_origin(&y_plane, origin, (width, 8), start, end) else {
        return Ok(false);
    };
    let chroma = match (u_plane, v_plane) {
        (Some(u_p), Some(v_p)) if chroma_used => {
            let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
            let window = reach_origin(&u_p, half(origin), (width / 2, 4), half(start), half(end));
            let ((1, 1), true, Some((cl, ct))) = (
                (lookup.sub_x, lookup.sub_y),
                (u_p.stride, u_p.origin_y, u_p.rows) == (v_p.stride, v_p.origin_y, v_p.rows),
                window,
            ) else {
                return Ok(false);
            };
            Some((
                u_p.samples,
                v_p.samples,
                u_p.width,
                u_p.stride,
                (cl + CDEF_TAP_REACH, ct + CDEF_TAP_REACH - u_p.origin_y),
            ))
        }
        _ => None,
    };
    let Some(Some(unit)) = lookup.units.get(strength_index) else {
        return Ok(false);
    };
    let blocks = lookup.segment_planes(r, c, dst_u.is_some())?;
    if blocks.iter().all(|b| !b.luma && !b.chroma) {
        return Ok(true);
    }
    if luma_used {
        let lo = (
            left + CDEF_TAP_REACH,
            top + CDEF_TAP_REACH - y_plane.origin_y,
        );
        if let Some(y) = S::u16_slice(y_plane.samples) {
            scratch
                .luma
                .gather_with(backend, y, y_plane.width, y_plane.stride, lo)
        } else if let Some(y) = S::u8_slice(y_plane.samples) {
            if unit.luma_bytes_suffice() {
                scratch
                    .luma
                    .gather_bytes_with(backend, y, y_plane.width, y_plane.stride, lo)
            } else {
                scratch
                    .luma
                    .gather_with(backend, y, y_plane.width, y_plane.stride, lo)
            }
        } else {
            false
        }
        .then_some(())
        .ok_or(CdefError::Workspace)?;
    }
    if let Some((u, v, cw, cs, co)) = chroma {
        if let (Some(u), Some(v)) = (S::u16_slice(u), S::u16_slice(v)) {
            scratch.pair.gather_with(backend, u, v, cw, cs, co)
        } else if let (Some(u), Some(v)) = (S::u8_slice(u), S::u8_slice(v)) {
            if unit.chroma_bytes_suffice() {
                scratch.pair.gather_bytes_with(backend, u, v, cw, cs, co)
            } else {
                scratch.pair.gather_with(backend, u, v, cw, cs, co)
            }
        } else {
            false
        }
        .then_some(())
        .ok_or(CdefError::Workspace)?;
    }
    let (x0, y0) = origin;
    let mut discarded;
    let luma_rows = if let Some(dst_y) = dst_y {
        dst_y
            .rows_from(x0, y0, width, 8)
            .ok_or(CdefError::Workspace)?
    } else {
        discarded = [S::default(); 8 * 8 * CDEF_SEGMENT_BLOCKS];
        (&mut discarded[..], width)
    };
    let chroma_rows = match (chroma, dst_u, dst_v) {
        (Some(_), Some(u), Some(v)) => Some([
            u.rows_from(x0 >> 1, y0 >> 1, width / 2, 4)
                .ok_or(CdefError::Workspace)?,
            v.rows_from(x0 >> 1, y0 >> 1, width / 2, 4)
                .ok_or(CdefError::Workspace)?,
        ]),
        (Some(_), _, _) => return Err(CdefError::Workspace),
        _ => None,
    };
    let chroma_out = chroma_rows.map(|planes| (&scratch.pair, planes));
    if !cdef_filter_segment_with(
        backend,
        &scratch.luma,
        unit,
        blocks,
        [false; 3],
        (luma_rows, chroma_out),
    ) {
        return Err(CdefError::Workspace);
    }
    Ok(true)
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
fn compute_cdef_block<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    bounds @ (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): MiTileBounds,
    params: CdefFrameParams,
    planes: CdefSegmentBlock,
    pad: &mut [u16; CDEF_PADDED_AREA],
    &(luma_snap, u_snap, v_snap): &SrcStrips<'_, S>,
    (dst_y, dst_u, dst_v): DstStripRefs<'_, '_, S>,
) -> Result<(), CdefError> {
    let (x0, y0) = (c << MI_SIZE_LOG2, r << MI_SIZE_LOG2);
    let (block_w, block_h) = (
        8.min(luma_snap.width.saturating_sub(x0)),
        8.min(luma_snap.frame_height.saturating_sub(y0)),
    );
    if block_w == 0 || block_h == 0 {
        return Ok(());
    }
    let [pri_base, sec_str, uv_pri, uv_sec] =
        [params.y_pri, params.y_sec, params.uv_pri, params.uv_sec].map(|s| s << lookup.coeff_shift);
    let inside_x = (mi_cols * MI_SIZE).min(luma_snap.width);
    let inside_y = (mi_rows * MI_SIZE).min(luma_snap.frame_height);
    let luma_interior = block_is_interior(
        (x0, y0),
        (block_w, block_h),
        (mi_col_start * MI_SIZE, mi_row_start * MI_SIZE),
        (inside_x, inside_y),
    );
    let luma_pad_ready = luma_interior && planes.luma && (sec_str != 0 || pri_base != 0);
    let mut luma_flat = false;
    if luma_pad_ready {
        gather_interior_pad(backend, luma_snap, pad, (x0, y0, block_w, block_h))?;
        luma_flat = S::MAX_VALUE > u16::from(u8::MAX)
            && lookup.coeff_shift > 0
            && cdef_window_flat_with::<CDEF_PADDED_SIDE, 12, 12, 1>(backend, pad);
    }
    let (y_dir, var) = if (pri_base == 0 && uv_pri == 0) || luma_flat {
        (0, 0)
    } else {
        if !luma_pad_ready {
            for i in 0..8 {
                let src = luma_snap
                    .row(y0 + i.min(block_h - 1))
                    .and_then(|row| row.get(x0..x0 + block_w))
                    .ok_or(CdefError::Geometry)?;
                let start = (i + 2) * CDEF_PADDED_SIDE + 2;
                let dst = pad.get_mut(start..start + 8).ok_or(CdefError::Workspace)?;
                for (j, cell) in dst.iter_mut().enumerate() {
                    *cell = src[j.min(block_w - 1)].to_u16();
                }
            }
        }
        cdef_direction_padded_with(backend, pad, lookup.coeff_shift)
    };
    let [y_filter, uv_filter] =
        cdef_strengths(params, lookup.coeff_shift, (lookup.sub_x, lookup.sub_y))
            .filters(y_dir, var);
    if let Some(dst_y) = dst_y
        && planes.luma
        && (y_filter.pri_str != 0 || sec_str != 0)
        && !luma_flat
    {
        if luma_pad_ready {
            filter_pad_into(
                backend,
                dst_y,
                pad,
                (x0, y0, block_w, block_h),
                &y_filter,
                false,
            )?;
        } else {
            filter_plane_block(backend, luma_snap, bounds, (0, 0), &y_filter, pad, dst_y)?;
        }
    }
    if (uv_pri == 0 && uv_sec == 0) || !planes.chroma {
        return Ok(());
    }
    if let (Some(u_snap), Some(v_snap), Some(dst_u), Some(dst_v)) = (u_snap, v_snap, dst_u, dst_v) {
        if compute_chroma_pair(
            backend,
            lookup,
            bounds,
            &uv_filter,
            pad,
            (u_snap, v_snap),
            (dst_u, dst_v),
        )? {
            return Ok(());
        }
        let sub = (lookup.sub_x, lookup.sub_y);
        filter_plane_block(backend, u_snap, bounds, sub, &uv_filter, pad, dst_u)?;
        filter_plane_block(backend, v_snap, bounds, sub, &uv_filter, pad, dst_v)?;
    }
    Ok(())
}

fn compute_chroma_pair<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): MiTileBounds,
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (u_snap, v_snap): (PlaneStrip<'_, S>, PlaneStrip<'_, S>),
    (dst_u, dst_v): (&mut PlaneStripMut<'_, S>, &mut PlaneStripMut<'_, S>),
) -> Result<bool, CdefError> {
    let (sub_x, sub_y) = (lookup.sub_x, lookup.sub_y);
    let (w, h) = (8 >> sub_x, 8 >> sub_y);
    if (w, h) != (CHROMA_PAIR_SIDE, CHROMA_PAIR_SIDE) {
        return Ok(false);
    }
    let (x0, y0) = ((c * MI_SIZE) >> sub_x, (r * MI_SIZE) >> sub_y);
    let inside = (
        ((mi_cols * MI_SIZE) >> sub_x).min(u_snap.width),
        ((mi_rows * MI_SIZE) >> sub_y).min(u_snap.frame_height),
    );
    let start = (
        (mi_col_start * MI_SIZE) >> sub_x,
        (mi_row_start * MI_SIZE) >> sub_y,
    );
    if !(block_is_interior((x0, y0), (w, h), start, inside)
        && y0 >= dst_u.origin_y
        && y0 + h <= dst_u.end_y()
        && y0 >= u_snap.origin_y + CDEF_TAP_REACH
        && y0 + h + CDEF_TAP_REACH <= u_snap.end_y()
        && x0 + w + CDEF_TAP_REACH <= u_snap.width
        && (u_snap.stride, u_snap.origin_y, u_snap.rows)
            == (v_snap.stride, v_snap.origin_y, v_snap.rows))
    {
        return Ok(false);
    }
    let base = (y0 - u_snap.origin_y - CDEF_TAP_REACH) * u_snap.stride + (x0 - CDEF_TAP_REACH);
    if !cdef_gather_chroma_pair_with(
        backend,
        u_snap.samples,
        v_snap.samples,
        base,
        u_snap.stride,
        pad,
    ) {
        return Err(CdefError::Workspace);
    }
    if S::MAX_VALUE > u16::from(u8::MAX)
        && filter.coeff_shift > 0
        && cdef_window_flat_with::<CDEF_PAIR_STRIDE, 8, 16, 2>(backend, pad)
    {
        return Ok(true);
    }
    let mut output = [0u16; CDEF_PAIR_OUTPUT];
    if !cdef_filter_block_chroma_pair_with(backend, pad, h, filter, &mut output) {
        return Err(CdefError::Workspace);
    }
    let u_rows = dst_u.rows_from(x0, y0, w, h).ok_or(CdefError::Workspace)?;
    let v_rows = dst_v.rows_from(x0, y0, w, h).ok_or(CdefError::Workspace)?;
    cdef_publish_chroma_pair_with(backend, &output, [u_rows, v_rows])
        .then_some(true)
        .ok_or(CdefError::Workspace)
}

fn filter_plane_block<S: ReconSample>(
    backend: SimdBackend,
    snap: PlaneStrip<'_, S>,
    (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): MiTileBounds,
    (sub_x, sub_y): (usize, usize),
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    dst: &mut PlaneStripMut<'_, S>,
) -> Result<(), CdefError> {
    let (x0, y0) = ((c * MI_SIZE) >> sub_x, (r * MI_SIZE) >> sub_y);
    let (w, h) = (
        (8 >> sub_x).min(snap.width.saturating_sub(x0)),
        (8 >> sub_y).min(snap.frame_height.saturating_sub(y0)),
    );
    if w == 0 || h == 0 {
        return Ok(());
    }
    let (inside_x, inside_y) = (
        ((mi_cols * MI_SIZE) >> sub_x).min(snap.width),
        ((mi_rows * MI_SIZE) >> sub_y).min(snap.frame_height),
    );
    let (start_x, start_y) = (
        (mi_col_start * MI_SIZE) >> sub_x,
        (mi_row_start * MI_SIZE) >> sub_y,
    );
    if block_is_interior((x0, y0), (w, h), (start_x, start_y), (inside_x, inside_y)) {
        gather_interior_pad(backend, snap, pad, (x0, y0, w, h))?;
        return filter_pad_into(backend, dst, pad, (x0, y0, w, h), filter, false);
    }
    pad[..CDEF_PADDED_SIDE * CDEF_PADDED_SIDE].fill(CDEF_UNAVAILABLE);
    let src_x0 = x0.saturating_sub(CDEF_TAP_REACH).max(start_x);
    let src_x1 = (x0 + w + CDEF_TAP_REACH).min(inside_x);
    let dst_x = (src_x0 as isize - x0 as isize + CDEF_TAP_REACH as isize) as usize;
    copy_pad_rows(
        snap,
        pad,
        (src_x0, src_x1 - src_x0, dst_x),
        h + 2 * CDEF_TAP_REACH,
        y0 as isize - CDEF_TAP_REACH as isize,
        Some(&(start_y as isize..inside_y as isize)),
    )?;
    filter_pad_into(backend, dst, pad, (x0, y0, w, h), filter, true)
}

#[inline]
fn copy_pad_rows<S: ReconSample>(
    snap: PlaneStrip<'_, S>,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (src_x, w, dst_x): (usize, usize, usize),
    rows: usize,
    y_base: isize,
    valid_y: Option<&core::ops::Range<isize>>,
) -> Result<(), CdefError> {
    for r in 0..rows {
        let sy = y_base + r as isize;
        if valid_y.is_some_and(|v| !v.contains(&sy)) {
            continue;
        }
        let src = snap
            .row(sy as usize)
            .and_then(|row| row.get(src_x..src_x + w))
            .ok_or(CdefError::Workspace)?;
        let out = pad
            .get_mut(r * CDEF_PADDED_SIDE + dst_x..r * CDEF_PADDED_SIDE + dst_x + w)
            .ok_or(CdefError::Workspace)?;
        for (d, s) in out.iter_mut().zip(src) {
            *d = s.to_u16();
        }
    }
    Ok(())
}

fn block_is_interior(
    (x0, y0): (usize, usize),
    (w, h): (usize, usize),
    (start_x, start_y): (usize, usize),
    (inside_x, inside_y): (usize, usize),
) -> bool {
    x0 >= start_x + CDEF_TAP_REACH
        && y0 >= start_y + CDEF_TAP_REACH
        && x0 + w - 1 + CDEF_TAP_REACH < inside_x
        && y0 + h - 1 + CDEF_TAP_REACH < inside_y
}

fn gather_interior_pad<S: ReconSample>(
    backend: SimdBackend,
    snap: PlaneStrip<'_, S>,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (x0, y0, w, h): (usize, usize, usize, usize),
) -> Result<(), CdefError> {
    if y0 >= snap.origin_y + CDEF_TAP_REACH
        && y0 + h + CDEF_TAP_REACH <= snap.end_y()
        && let Some(ok) = cdef_gather_interior_rows(
            backend,
            snap.samples,
            snap.width,
            snap.stride,
            pad,
            x0,
            y0 - snap.origin_y,
            w,
            h,
        )
    {
        return ok.then_some(()).ok_or(CdefError::Workspace);
    }
    let reach = CDEF_TAP_REACH;
    copy_pad_rows(
        snap,
        pad,
        (x0 - reach, w + 2 * reach, 0),
        h + 2 * reach,
        (y0 - reach) as isize,
        None,
    )
}

fn filter_pad_into<T: ReconSample>(
    backend: SimdBackend,
    dst: &mut PlaneStripMut<'_, T>,
    pad: &[u16; CDEF_PADDED_AREA],
    (x0, y0, w, h): (usize, usize, usize, usize),
    filter: &CdefBlockFilter,
    has_unavailable: bool,
) -> Result<(), CdefError> {
    let write_h = h.min(dst.end_y().saturating_sub(y0));
    if write_h == 0 {
        return Ok(());
    }
    let (output, stride) = dst
        .rows_from(x0, y0, w, write_h)
        .ok_or(CdefError::Workspace)?;
    let ok = if has_unavailable {
        cdef_filter_block_boundary_to_valid_stride_with(
            backend, pad, w, write_h, filter, output, stride,
        )
    } else {
        cdef_filter_block_interior_to_valid_stride_with(
            backend, pad, w, write_h, filter, output, stride,
        )
    };
    ok.then_some(()).ok_or(CdefError::Workspace)
}

#[derive(Debug, thiserror::Error)]
pub enum CdefError {
    #[error("CDEF geometry computation went out of range")]
    Geometry,
    #[error("CDEF workspace sample access went out of bounds")]
    Workspace,
    #[error("CDEF stripe output storage could not be reserved")]
    Allocation(splot_recon::PlaneId),
}

impl CdefError {
    pub(crate) const fn alloc_plane(&self) -> Option<splot_recon::PlaneId> {
        match self {
            Self::Allocation(p) => Some(*p),
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "cdef_tests.rs"]
mod tests;
