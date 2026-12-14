// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_recon::{
    CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_PAIR_OUTPUT, CDEF_PAIR_STRIDE, CDEF_SEGMENT_BLOCKS,
    CDEF_UNAVAILABLE, CDEF_UV_DIR, CdefBlockFilter, CdefLumaSegment, CdefPairSegment,
    CdefSegmentBlock, CdefStrengths, CdefUnitFilters, PlaneId, ReconSample,
    cdef_direction_padded_with, cdef_filter_block_boundary_to_valid_stride_with,
    cdef_filter_block_chroma_pair_with, cdef_filter_block_interior_to_valid_stride_with,
    cdef_filter_segment_with, cdef_gather_chroma_pair_with, cdef_gather_interior_rows,
    cdef_publish_chroma_pair_with, cdef_row_holds_value_with, cdef_window_flat_with,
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
    origin_y: usize,
    rows: usize,
    stride: usize,
    width: usize,
    y: usize,
) -> Option<std::ops::Range<usize>> {
    let local = y.checked_sub(origin_y)?;
    let start = (local < rows).then(|| local.checked_mul(stride))??;
    Some(start..start.checked_add(width)?)
}

impl<'a, T> PlaneStrip<'a, T> {
    #[inline]
    pub(crate) const fn dense(
        samples: &'a [T],
        width: usize,
        frame_height: usize,
        origin_y: usize,
        rows: usize,
    ) -> Self {
        Self {
            samples,
            width,
            stride: width,
            frame_height,
            origin_y,
            rows,
        }
    }

    #[inline]
    pub(crate) const fn end_y(self) -> usize {
        self.origin_y + self.rows
    }

    #[inline]
    pub(crate) fn row(self, y: usize) -> Option<&'a [T]> {
        self.samples.get(strip_row_range(
            self.origin_y,
            self.rows,
            self.stride,
            self.width,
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

impl<'a, T> PlaneStripMut<'a, T> {
    #[inline]
    pub(crate) const fn end_y(&self) -> usize {
        self.origin_y + self.rows
    }

    #[inline]
    pub(crate) fn into_strip(self) -> PlaneStrip<'a, T> {
        PlaneStrip {
            samples: self.samples,
            width: self.width,
            stride: self.stride,
            frame_height: self.frame_height,
            origin_y: self.origin_y,
            rows: self.rows,
        }
    }

    #[inline]
    pub(crate) fn row_mut(&mut self, y: usize) -> Option<&mut [T]> {
        self.samples.get_mut(strip_row_range(
            self.origin_y,
            self.rows,
            self.stride,
            self.width,
            y,
        )?)
    }

    #[inline]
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
    strengths.reserve(cdef.strengths.len());
    for set in cdef.strengths.as_slice() {
        strengths.push(CdefFrameParams {
            y_pri: i32::from(set.y_pri_strength),
            y_sec: i32::from(set.y_sec_strength),
            uv_pri: i32::from(set.uv_pri_strength),
            uv_sec: i32::from(set.uv_sec_strength),
            damping,
        });
    }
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

    fn strength_for_mi(&self, mi_row: usize, mi_col: usize) -> Result<Option<usize>, CdefError> {
        let row = mi_row / CDEF_UNIT_MI;
        let col = mi_col / CDEF_UNIT_MI;
        if row >= self.rows || col >= self.cols {
            return Ok(None);
        }
        let &value = self
            .values
            .get(row * self.cols + col)
            .ok_or(CdefError::Geometry)?;
        Ok((value != CDEF_UNIT_UNSET).then_some(usize::from(value)))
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

    fn segment_skipped(&self, mi_row: usize, mi_col: usize) -> Option<[bool; CDEF_SEGMENT_BLOCKS]> {
        if mi_col + SEGMENT_MI > self.cols {
            return None;
        }
        let start = mi_row / STEP4 * self.cols.div_ceil(STEP4) + mi_col / STEP4;
        let blocks = self
            .skipped_8x8
            .get(start..)?
            .first_chunk::<CDEF_SEGMENT_BLOCKS>()?;
        Some(blocks.map(|skipped| skipped != 0))
    }

    fn all_skipped_8x8(&self, mi_row: usize, mi_col: usize) -> Result<bool, CdefError> {
        self.skipped_8x8
            .get(mi_row / STEP4 * self.cols.div_ceil(STEP4) + mi_col / STEP4)
            .map(|&skipped| skipped != 0)
            .ok_or(CdefError::Geometry)
    }

    pub(crate) fn fits(&self, mi_size: (usize, usize)) -> bool {
        (self.rows, self.cols) == mi_size
    }
}

fn validate_grid_len(rows: usize, cols: usize, len: usize) -> Result<(), CdefError> {
    if len == rows.checked_mul(cols).ok_or(CdefError::Geometry)? {
        Ok(())
    } else {
        Err(CdefError::Geometry)
    }
}

/// Reusable worker-local scratch for [`cdef_filter_strip`].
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
    pub(crate) fill_flat: [bool; 3],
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
        for r in (r0.max(r_start)..(r0 + CDEF_UNIT_MI).min(r_end)).step_by(STEP4) {
            for c in (c0..(c0 + CDEF_UNIT_MI).min(mi_cols)).step_by(STEP4) {
                if !skip_grid.all_skipped_8x8(r, c)? {
                    return Ok(zero);
                }
            }
        }
        Ok([true; 2])
    };
    let mut identity = [true; 2];
    for unit_row in r_start / CDEF_UNIT_MI..r_end.div_ceil(CDEF_UNIT_MI) {
        for unit_col in 0..mi_cols.div_ceil(CDEF_UNIT_MI) {
            let [luma, chroma] = unit(unit_row, unit_col).unwrap_or([false; 2]);
            identity = [identity[0] && luma, identity[1] && chroma];
            if identity == [false; 2] {
                return identity;
            }
        }
    }
    identity
}

fn cdef_strengths(
    params: CdefFrameParams,
    coeff_shift: u32,
    (sub_x, sub_y): (usize, usize),
) -> CdefStrengths {
    CdefStrengths {
        y_pri: params.y_pri,
        y_sec: params.y_sec,
        uv_pri: params.uv_pri,
        uv_sec: params.uv_sec,
        damping: params.damping,
        coeff_shift,
        uv_dir: CDEF_UV_DIR[sub_x][sub_y],
    }
}

pub(crate) fn cdef_units(
    strengths: &[CdefFrameParams],
    coeff_shift: u32,
    subsampling: (usize, usize),
) -> [Option<CdefUnitFilters>; 8] {
    core::array::from_fn(|index| {
        let params = *strengths.get(index)?;
        Some(CdefUnitFilters::new(&cdef_strengths(
            params,
            coeff_shift,
            subsampling,
        )))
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
        let luma_lossless = self
            .lossless_grid
            .is_some_and(|grid| grid.cdef_luma_lossless(r, c));
        let chroma_lossless = self
            .lossless_grid
            .is_some_and(|grid| grid.cdef_chroma_lossless(r, c));
        if luma_lossless && (!has_chroma || chroma_lossless) {
            return Ok(None);
        }
        Ok(Some(CdefSegmentBlock {
            luma: !luma_lossless,
            chroma: !chroma_lossless,
        }))
    }

    fn segment_planes(
        &self,
        r: usize,
        c: usize,
        has_chroma: bool,
    ) -> Result<[CdefSegmentBlock; CDEF_SEGMENT_BLOCKS], CdefError> {
        if self.lossless_grid.is_none() {
            let skipped = match self.skip_grid {
                None => Some([false; CDEF_SEGMENT_BLOCKS]),
                Some(grid) => grid.segment_skipped(r, c),
            };
            if let Some(skipped) = skipped {
                return Ok(skipped.map(|s| CdefSegmentBlock {
                    luma: !s,
                    chroma: !s,
                }));
            }
        }
        let mut blocks = [CdefSegmentBlock::default(); CDEF_SEGMENT_BLOCKS];
        for (block, planes) in blocks.iter_mut().enumerate() {
            if let Some(filtered) = self.block_planes(r, c + STEP4 * block, has_chroma)? {
                *planes = filtered;
            }
        }
        Ok(blocks)
    }
}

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

fn cdef_params_guarantee_write(params: CdefFrameParams, plane: PlaneId) -> bool {
    match plane {
        PlaneId::Y => params.y_sec != 0,
        PlaneId::U | PlaneId::V => params.uv_pri != 0 || params.uv_sec != 0,
    }
}

fn fill_strip_rect<T: ReconSample>(
    dst: &mut PlaneStripMut<'_, T>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    value: u16,
) -> Result<(), CdefError> {
    let val = T::try_from_u16(value).map_err(|_| CdefError::Workspace)?;
    let write_h = h.min(dst.end_y().saturating_sub(y));
    let write_w = w.min(dst.width.saturating_sub(x));
    if write_h == 0 || write_w == 0 {
        return Ok(());
    }
    let (samples, stride) = dst
        .rows_from(x, y, write_w, write_h)
        .ok_or(CdefError::Workspace)?;
    for row in samples.chunks_mut(stride).take(write_h) {
        row.get_mut(..write_w)
            .ok_or(CdefError::Workspace)?
            .fill(val);
    }
    Ok(())
}

/// Copies into `dst` the deblocked samples of 8x8 blocks in MI rows `r_start..r_end` that CDEF
/// may leave untouched when writing out-of-place. Caller guarantees `lookup.lossless_grid.is_none()`.
pub(crate) fn copy_unfiltered_cdef_blocks<T: ReconSample>(
    lookup: &CdefLookup<'_>,
    plane: PlaneId,
    src: PlaneStrip<'_, T>,
    dst: &mut PlaneStripMut<'_, T>,
    (r_start, r_end): (usize, usize),
) -> Result<(), CdefError> {
    let (sx, sy) = if plane == PlaneId::Y {
        (0, 0)
    } else {
        (lookup.sub_x, lookup.sub_y)
    };
    let (mi_cols, width, end_y) = (lookup.mi_cols, dst.width, dst.end_y());
    let skip_cols = mi_cols.div_ceil(STEP4);
    let per_block = lookup.skip_grid.is_some();
    let mut r = r_start;
    while r < r_end {
        let next = if per_block {
            r + STEP4
        } else {
            ((r / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI).min(r_end)
        };
        let (y0, y1) = ((r * MI_SIZE) >> sy, ((next * MI_SIZE) >> sy).min(end_y));
        let skip_row = lookup.skip_grid.map(|g| {
            let off = (r / STEP4) * skip_cols;
            g.skipped_8x8
                .get(off..off + skip_cols)
                .ok_or(CdefError::Geometry)
        });
        let skip_row = skip_row.transpose()?;
        let mut run = None;
        let mut mark = |kept: bool, c: usize| -> Result<(), CdefError> {
            match (kept, run) {
                (true, None) => run = Some(c),
                (false, Some(start)) => {
                    run = None;
                    let (x0, x1) = ((start * MI_SIZE) >> sx, ((c * MI_SIZE) >> sx).min(width));
                    let (rows, span_w) = (y1.saturating_sub(y0), x1.saturating_sub(x0));
                    if rows == 0 || span_w == 0 {
                        return Ok(());
                    }
                    let s0 = y0
                        .checked_sub(src.origin_y)
                        .and_then(|d| d.checked_mul(src.stride))
                        .and_then(|d| d.checked_add(x0))
                        .ok_or(CdefError::Workspace)?;
                    let d0 = y0
                        .checked_sub(dst.origin_y)
                        .and_then(|d| d.checked_mul(dst.stride))
                        .and_then(|d| d.checked_add(x0))
                        .ok_or(CdefError::Workspace)?;
                    let s_need = (rows - 1) * src.stride + span_w;
                    let d_need = (rows - 1) * dst.stride + span_w;
                    let s_sl = src
                        .samples
                        .get(s0..s0 + s_need)
                        .ok_or(CdefError::Workspace)?;
                    let d_sl = dst
                        .samples
                        .get_mut(d0..d0 + d_need)
                        .ok_or(CdefError::Workspace)?;
                    if span_w == dst.width && src.stride == span_w && dst.stride == span_w {
                        d_sl.copy_from_slice(s_sl);
                    } else {
                        for (dr, sr) in d_sl.chunks_mut(dst.stride).zip(s_sl.chunks(src.stride)) {
                            dr[..span_w].copy_from_slice(&sr[..span_w]);
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        };
        let mut c = 0;
        while c < mi_cols {
            let unit_end = ((c / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI).min(mi_cols);
            let written = lookup
                .grid
                .strength_for_mi(r, c)?
                .and_then(|idx| lookup.strengths.get(idx))
                .is_some_and(|&p| cdef_params_guarantee_write(p, plane));
            if !written || !per_block {
                mark(!written, c)?;
                c = unit_end;
                continue;
            }
            if let Some(srow) = skip_row {
                while c < unit_end {
                    mark(srow[c / STEP4] != 0, c)?;
                    c += STEP4;
                }
            }
        }
        mark(false, mi_cols)?;
        r = next;
    }
    Ok(())
}

/// Filters one 8-luma-row strip (`r = y_luma / 4`) in place into `dst`, reading deblocked tap
/// rows from `src`.
pub(crate) fn cdef_filter_strip<T: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    r: usize,
    (src_y, src_u, src_v): (
        PlaneStrip<'_, T>,
        Option<PlaneStrip<'_, T>>,
        Option<PlaneStrip<'_, T>>,
    ),
    (mut dst_y, mut dst_u, mut dst_v): DstStrips<'_, T>,
    scratch: &mut CdefStripScratch,
) -> Result<(), CdefError> {
    if lookup
        .skip_grid
        .is_some_and(|grid| !grid.fits((lookup.mi_rows, lookup.mi_cols)))
    {
        return Err(CdefError::Geometry);
    }
    let row_span = tile_span(lookup.tile_row_starts, r, lookup.mi_rows);
    let has_chroma = dst_u.is_some() && dst_v.is_some();
    let mut c = 0;
    while c < lookup.mi_cols {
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
                row_span,
                src_y,
                src_u.filter(|_| has_chroma),
                src_v.filter(|_| has_chroma),
            )
        {
            if lookup.fill_flat != [false; 3] {
                if lookup.fill_flat[0]
                    && (params.y_pri != 0 || params.y_sec != 0)
                    && let Some(dst) = dst_y.as_mut()
                {
                    let v = src_y
                        .row(r * MI_SIZE)
                        .and_then(|row| row.get(c * MI_SIZE))
                        .ok_or(CdefError::Workspace)?
                        .to_u16();
                    fill_strip_rect(dst, c * MI_SIZE, r * MI_SIZE, CDEF_UNIT_MI * MI_SIZE, 8, v)?;
                }
                if has_chroma && (params.uv_pri != 0 || params.uv_sec != 0) {
                    let (cx, cy, cw, ch) = (
                        (c * MI_SIZE) >> lookup.sub_x,
                        (r * MI_SIZE) >> lookup.sub_y,
                        (CDEF_UNIT_MI * MI_SIZE) >> lookup.sub_x,
                        8 >> lookup.sub_y,
                    );
                    for (flag, src, dst) in [
                        (lookup.fill_flat[1], src_u, dst_u.as_mut()),
                        (lookup.fill_flat[2], src_v, dst_v.as_mut()),
                    ] {
                        if let (true, Some(src), Some(dst)) = (flag, src, dst) {
                            let v = src
                                .row(cy)
                                .and_then(|row| row.get(cx))
                                .ok_or(CdefError::Workspace)?
                                .to_u16();
                            fill_strip_rect(dst, cx, cy, cw, ch, v)?;
                        }
                    }
                }
            }
            c = unit_end;
            continue;
        }
        while c < unit_end.min(lookup.mi_cols) {
            if c.is_multiple_of(SEGMENT_MI)
                && let Some(params) = params
                && cdef_segment(
                    backend,
                    lookup,
                    (params, strength_index),
                    (r, c),
                    row_span,
                    scratch,
                    (src_y, src_u, src_v),
                    (dst_y.as_mut(), dst_u.as_mut(), dst_v.as_mut()),
                )?
            {
                c += SEGMENT_MI;
                continue;
            }
            if let Some(planes) = lookup.block_planes(r, c, has_chroma)? {
                let params = params.ok_or(CdefError::Geometry)?;
                let col_span = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
                compute_cdef_block(
                    backend,
                    lookup,
                    (r, c, row_span, col_span),
                    params,
                    planes,
                    &mut scratch.pad,
                    (src_y, src_u, src_v),
                    (dst_y.as_mut(), dst_u.as_mut(), dst_v.as_mut()),
                )?;
            }
            c += STEP4;
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn flat_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    params: CdefFrameParams,
    (r, c): (usize, usize),
    (row_start, row_end): (usize, usize),
    y_plane: PlaneStrip<'_, S>,
    u_plane: Option<PlaneStrip<'_, S>>,
    v_plane: Option<PlaneStrip<'_, S>>,
) -> bool {
    let luma = params.y_pri != 0 || params.y_sec != 0;
    let chroma = u_plane
        .zip(v_plane)
        .filter(|_| params.uv_pri != 0 || params.uv_sec != 0);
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
    let (col_start, col_end) = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
    let start = (col_start * MI_SIZE, row_start * MI_SIZE);
    let end = (col_end * MI_SIZE, row_end * MI_SIZE);
    let origin = (c * MI_SIZE, r * MI_SIZE);
    if luma && !flat_window::<S, 64, 8>(backend, y_plane, origin, start, end) {
        return false;
    }
    if let Some((u_plane, v_plane)) = chroma {
        if (lookup.sub_x, lookup.sub_y) != (1, 1) {
            return false;
        }
        let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
        let (orig, start_c, end_c) = (half(origin), half(start), half(end));
        if !flat_window::<S, 32, 4>(backend, u_plane, orig, start_c, end_c)
            || !flat_window::<S, 32, 4>(backend, v_plane, orig, start_c, end_c)
        {
            return false;
        }
    }
    true
}

fn reach_origin<S: ReconSample>(
    plane: PlaneStrip<'_, S>,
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

fn flat_window<S: ReconSample, const W: usize, const H: usize>(
    backend: SimdBackend,
    plane: PlaneStrip<'_, S>,
    origin: (usize, usize),
    start: (usize, usize),
    end: (usize, usize),
) -> bool {
    let width = W + 2 * CDEF_TAP_REACH;
    let Some((left, top)) = reach_origin(plane, origin, (W, H), start, end) else {
        return false;
    };
    let Some(first) = (top - plane.origin_y)
        .checked_mul(plane.stride)
        .and_then(|r| r.checked_add(left))
    else {
        return false;
    };
    let Some(window) = (H + 2 * CDEF_TAP_REACH - 1)
        .checked_mul(plane.stride)
        .and_then(|r| r.checked_add(first))
        .and_then(|r| r.checked_add(width))
        .and_then(|end_off| plane.samples.get(first..end_off))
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
#[inline(never)]
fn cdef_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    (params, strength_index): (CdefFrameParams, usize),
    (r, c): (usize, usize),
    row_span: (usize, usize),
    scratch: &mut CdefStripScratch,
    (y_plane, u_plane, v_plane): (
        PlaneStrip<'_, S>,
        Option<PlaneStrip<'_, S>>,
        Option<PlaneStrip<'_, S>>,
    ),
    (dst_y, dst_u, dst_v): DstStripRefs<'_, '_, S>,
) -> Result<bool, CdefError> {
    let luma_used = params.y_pri != 0 || params.y_sec != 0 || params.uv_pri != 0;
    let chroma_used =
        (params.uv_pri != 0 || params.uv_sec != 0) && dst_u.is_some() && dst_v.is_some();
    if S::u16_slice(y_plane.samples).is_none() && S::u8_slice(y_plane.samples).is_none() {
        return Ok(false);
    }
    let (col_start, col_end) = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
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
    let Some((left, top)) = reach_origin(y_plane, origin, (width, 8), start, end) else {
        return Ok(false);
    };
    let chroma = match (u_plane, v_plane) {
        (Some(u_p), Some(v_p)) if chroma_used => {
            let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
            let window = reach_origin(u_p, half(origin), (width / 2, 4), half(start), half(end));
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
        let ok = if let Some(y) = S::u16_slice(y_plane.samples) {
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
        };
        if !ok {
            return Err(CdefError::Workspace);
        }
    }
    if let Some((u, v, cw, cs, co)) = chroma {
        let ok = if let (Some(u), Some(v)) = (S::u16_slice(u), S::u16_slice(v)) {
            scratch.pair.gather_with(backend, u, v, cw, cs, co)
        } else if let (Some(u), Some(v)) = (S::u8_slice(u), S::u8_slice(v)) {
            if unit.chroma_bytes_suffice() {
                scratch.pair.gather_bytes_with(backend, u, v, cw, cs, co)
            } else {
                scratch.pair.gather_with(backend, u, v, cw, cs, co)
            }
        } else {
            false
        };
        if !ok {
            return Err(CdefError::Workspace);
        }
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
        lookup.fill_flat,
        (luma_rows, chroma_out),
    ) {
        return Err(CdefError::Workspace);
    }
    Ok(true)
}

#[expect(clippy::too_many_arguments)]
fn compute_cdef_block<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): (
        usize,
        usize,
        (usize, usize),
        (usize, usize),
    ),
    params: CdefFrameParams,
    planes: CdefSegmentBlock,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (luma_snap, u_snap, v_snap): (
        PlaneStrip<'_, S>,
        Option<PlaneStrip<'_, S>>,
        Option<PlaneStrip<'_, S>>,
    ),
    (dst_y, dst_u, dst_v): DstStripRefs<'_, '_, S>,
) -> Result<(), CdefError> {
    let x0 = c << MI_SIZE_LOG2;
    let y0 = r << MI_SIZE_LOG2;
    let block_w = 8.min(luma_snap.width.saturating_sub(x0));
    let block_h = 8.min(luma_snap.frame_height.saturating_sub(y0));
    if block_w == 0 || block_h == 0 {
        return Ok(());
    }
    let pri_base = params.y_pri << lookup.coeff_shift;
    let sec_str = params.y_sec << lookup.coeff_shift;
    let uv_pri = params.uv_pri << lookup.coeff_shift;
    let uv_sec = params.uv_sec << lookup.coeff_shift;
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
        gather_interior_pad(backend, luma_snap, pad, x0, y0, block_w, block_h)?;
        luma_flat = S::MAX_VALUE > u16::from(u8::MAX)
            && lookup.coeff_shift > 0
            && cdef_window_flat_with::<CDEF_PADDED_SIDE, 12, 12, 1, CDEF_PADDED_AREA>(backend, pad);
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
    {
        if luma_flat {
            if lookup.fill_flat[0] {
                fill_strip_rect(dst_y, x0, y0, block_w, block_h, pad[0])?;
            }
        } else if luma_pad_ready {
            filter_pad_into(
                backend, dst_y, pad, x0, y0, block_w, block_h, &y_filter, false,
            )?;
        } else {
            filter_plane_block(
                backend,
                luma_snap,
                (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)),
                (0, 0),
                &y_filter,
                pad,
                dst_y,
            )?;
        }
    }
    if (uv_pri == 0 && uv_sec == 0) || !planes.chroma {
        return Ok(());
    }
    if let (Some(u_snap), Some(v_snap), Some(dst_u), Some(dst_v)) = (u_snap, v_snap, dst_u, dst_v) {
        if compute_chroma_pair(
            backend,
            lookup,
            (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)),
            &uv_filter,
            pad,
            (u_snap, v_snap),
            (dst_u, dst_v),
        )? {
            return Ok(());
        }
        let sub = (lookup.sub_x, lookup.sub_y);
        filter_plane_block(
            backend,
            u_snap,
            (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)),
            sub,
            &uv_filter,
            pad,
            dst_u,
        )?;
        filter_plane_block(
            backend,
            v_snap,
            (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)),
            sub,
            &uv_filter,
            pad,
            dst_v,
        )?;
    }
    Ok(())
}

fn compute_chroma_pair<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefLookup<'_>,
    (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): (
        usize,
        usize,
        (usize, usize),
        (usize, usize),
    ),
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (u_snap, v_snap): (PlaneStrip<'_, S>, PlaneStrip<'_, S>),
    (dst_u, dst_v): (&mut PlaneStripMut<'_, S>, &mut PlaneStripMut<'_, S>),
) -> Result<bool, CdefError> {
    let (w, h) = (8 >> lookup.sub_x, 8 >> lookup.sub_y);
    if (w, h) != (CHROMA_PAIR_SIDE, CHROMA_PAIR_SIDE) {
        return Ok(false);
    }
    let x0 = (c * MI_SIZE) >> lookup.sub_x;
    let y0 = (r * MI_SIZE) >> lookup.sub_y;
    let inside_x = ((mi_cols * MI_SIZE) >> lookup.sub_x).min(u_snap.width);
    let inside_y = ((mi_rows * MI_SIZE) >> lookup.sub_y).min(u_snap.frame_height);
    let start_x = (mi_col_start * MI_SIZE) >> lookup.sub_x;
    let start_y = (mi_row_start * MI_SIZE) >> lookup.sub_y;
    let span = w + 2 * CDEF_TAP_REACH;
    if !(block_is_interior((x0, y0), (w, h), (start_x, start_y), (inside_x, inside_y))
        && y0 >= dst_u.origin_y
        && y0 + h <= dst_u.end_y()
        && y0 >= u_snap.origin_y + CDEF_TAP_REACH
        && y0 + h + CDEF_TAP_REACH <= u_snap.end_y()
        && x0 - CDEF_TAP_REACH + span <= u_snap.width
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
        && cdef_window_flat_with::<CDEF_PAIR_STRIDE, 8, 16, 2, CDEF_PADDED_AREA>(backend, pad)
    {
        if lookup.fill_flat[1] {
            fill_strip_rect(dst_u, x0, y0, w, h, pad[0])?;
        }
        if lookup.fill_flat[2] {
            fill_strip_rect(dst_v, x0, y0, w, h, pad[1])?;
        }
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
    (r, c, (mi_row_start, mi_rows), (mi_col_start, mi_cols)): (
        usize,
        usize,
        (usize, usize),
        (usize, usize),
    ),
    (sub_x, sub_y): (usize, usize),
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    dst: &mut PlaneStripMut<'_, S>,
) -> Result<(), CdefError> {
    let x0 = (c * MI_SIZE) >> sub_x;
    let y0 = (r * MI_SIZE) >> sub_y;
    let w = (8 >> sub_x).min(snap.width.saturating_sub(x0));
    let h = (8 >> sub_y).min(snap.frame_height.saturating_sub(y0));
    if w == 0 || h == 0 {
        return Ok(());
    }
    let inside_x = ((mi_cols * MI_SIZE) >> sub_x).min(snap.width);
    let inside_y = ((mi_rows * MI_SIZE) >> sub_y).min(snap.frame_height);
    let start_x = (mi_col_start * MI_SIZE) >> sub_x;
    let start_y = (mi_row_start * MI_SIZE) >> sub_y;
    if block_is_interior((x0, y0), (w, h), (start_x, start_y), (inside_x, inside_y)) {
        gather_interior_pad(backend, snap, pad, x0, y0, w, h)?;
        return filter_pad_into(backend, dst, pad, x0, y0, w, h, filter, false);
    }
    pad[..CDEF_PADDED_SIDE * CDEF_PADDED_SIDE].fill(CDEF_UNAVAILABLE);
    let src_x0 = x0.saturating_sub(CDEF_TAP_REACH).max(start_x);
    let src_x1 = x0
        .saturating_add(w)
        .saturating_add(CDEF_TAP_REACH)
        .min(inside_x);
    let dst_x = (src_x0 as isize - x0 as isize + CDEF_TAP_REACH as isize) as usize;
    copy_pad_rows(
        snap,
        pad,
        (src_x0, src_x1 - src_x0, dst_x),
        h + 2 * CDEF_TAP_REACH,
        y0 as isize - CDEF_TAP_REACH as isize,
        Some(&(start_y as isize..inside_y as isize)),
    )?;
    filter_pad_into(backend, dst, pad, x0, y0, w, h, filter, true)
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
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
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
    copy_pad_rows(
        snap,
        pad,
        (x0 - CDEF_TAP_REACH, w + 2 * CDEF_TAP_REACH, 0),
        h + 2 * CDEF_TAP_REACH,
        (y0 - CDEF_TAP_REACH) as isize,
        None,
    )
}

#[expect(clippy::too_many_arguments)]
fn filter_pad_into<T: ReconSample>(
    backend: SimdBackend,
    dst: &mut PlaneStripMut<'_, T>,
    pad: &[u16; CDEF_PADDED_AREA],
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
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

#[cfg(test)]
#[path = "cdef_tests.rs"]
mod tests;
