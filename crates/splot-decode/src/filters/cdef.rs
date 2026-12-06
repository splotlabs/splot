// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{SimdBase, prelude::*, u8x16, u16x8, u16x16, u64x2};

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CDEF_PADDED_AREA, CDEF_PADDED_SIDE, CDEF_PAIR_OUTPUT, CDEF_PAIR_STRIDE,
    CDEF_SEGMENT_BLOCKS, CDEF_UNAVAILABLE, CDEF_UV_DIR, CdefBlockFilter, CdefLumaSegment,
    CdefPairSegment, CdefSegmentBlock, CdefStrengths, CdefUnitFilters, PlaneId, PlaneRect,
    ReconSample, cdef_direction_padded_with, cdef_filter_block_boundary_to_valid_stride_with,
    cdef_filter_block_chroma_pair_with, cdef_filter_block_interior_to_valid_stride_with,
    cdef_filter_segment_with, cdef_publish_chroma_pair_with,
};

use super::source::{DeblockedPlanes, FramePlane, StripeInitialization, StripePlane};

const MI_SIZE: usize = 4;
const MI_SIZE_LOG2: u32 = 2;
const CDEF_UNIT_MI: usize = 16;
const STEP4: usize = 2;
const CHROMA_PAIR_SIDE: usize = 4;
const CHROMA_PAIR_SPAN: usize = CHROMA_PAIR_SIDE + 2 * CDEF_TAP_REACH;
const SEGMENT_MI: usize = STEP4 * CDEF_SEGMENT_BLOCKS;

/// Resolves the MI span of the tile containing `pos`.
///
/// `starts` carries an end sentinel, so consecutive pairs bound one tile. It is
/// `None` unless the frame sets `disable_loopfilters_across_tiles`, in which
/// case AV2 keeps CDEF inside the frame and the span is the whole picture.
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

pub(crate) const CDEF_UNIT_UNSET: u8 = u8::MAX;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CdefUnitGrid {
    rows: usize,
    cols: usize,
    values: Vec<u8>,
}

impl CdefUnitGrid {
    pub(crate) fn new(rows: usize, cols: usize, values: Vec<u8>) -> Result<Self, CdefError> {
        validate_grid_len(rows, cols, values.len())?;
        Ok(Self { rows, cols, values })
    }

    pub(crate) fn into_values(self) -> Vec<u8> {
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

/// Whether each 8x8 block of a `rows` by `cols` MI frame, clipped to the
/// frame, is all skipped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CdefSkipGrid {
    rows: usize,
    cols: usize,
    skipped_8x8: Vec<u8>,
}

impl CdefSkipGrid {
    /// Reduces the MI cells `values` (1 for skipped) in place. Each block
    /// lands at or before its own first cell, so no unread cell is lost.
    pub(crate) fn new(rows: usize, cols: usize, mut values: Vec<u8>) -> Result<Self, CdefError> {
        validate_grid_len(rows, cols, values.len())?;
        let blocks = cols.div_ceil(STEP4);
        for row in (0..rows).step_by(STEP4) {
            let top = row * cols;
            let bottom = (row + 1).min(rows - 1) * cols;
            let dst = row / STEP4 * blocks;
            for block in 0..cols / STEP4 {
                let col = block * STEP4;
                let skipped = values[top + col..top + col + STEP4] == [1, 1]
                    && values[bottom + col..bottom + col + STEP4] == [1, 1];
                values[dst + block] = u8::from(skipped);
            }
            if !cols.is_multiple_of(STEP4) {
                let col = cols - 1;
                values[dst + col / STEP4] =
                    u8::from(values[top + col] == 1 && values[bottom + col] == 1);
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

    /// [`CdefSkipGrid::all_skipped_8x8`] of the `CDEF_SEGMENT_BLOCKS` blocks
    /// from `(mi_row, mi_col)` on, or `None` unless they all lie inside the
    /// frame.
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

    /// Whether the 8x8 block at the even MI position `(mi_row, mi_col)` is all
    /// skipped.
    fn all_skipped_8x8(&self, mi_row: usize, mi_col: usize) -> Result<bool, CdefError> {
        self.skipped_8x8
            .get(mi_row / STEP4 * self.cols.div_ceil(STEP4) + mi_col / STEP4)
            .map(|&skipped| skipped != 0)
            .ok_or(CdefError::Geometry)
    }

    fn fits(&self, mi_size: (usize, usize)) -> bool {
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

pub(crate) struct CdefFrame<'a, T: ReconSample> {
    pub(crate) deblocked_y: FramePlane<'a, T>,
    pub(crate) deblocked_u: Option<FramePlane<'a, T>>,
    pub(crate) deblocked_v: Option<FramePlane<'a, T>>,
    pub(crate) filtered_y: StripePlane<T>,
    pub(crate) filtered_u: Option<StripePlane<T>>,
    pub(crate) filtered_v: Option<StripePlane<T>>,
}

struct CdefBlockLookup<'a> {
    strengths: &'a [CdefFrameParams],
    grid: &'a CdefUnitGrid,
    tile_row_starts: Option<&'a [u32]>,
    tile_col_starts: Option<&'a [u32]>,
    skip_grid: Option<&'a CdefSkipGrid>,
    lossless_grid: Option<&'a crate::filters::lossless::LosslessBlockGrid>,
    mi_rows: usize,
    mi_cols: usize,
    sub_x: usize,
    sub_y: usize,
    has_chroma: bool,
    coeff_shift: u32,
    /// Planes whose stripe does not yet hold the deblocked samples, so a flat
    /// block must still be written.
    fill_flat: [bool; 3],
    /// The filters of each of the first strength sets.
    units: &'a [Option<CdefUnitFilters>; 8],
}

#[derive(Clone, Copy)]
struct CdefPlaneGeometry {
    width: usize,
    frame_height: usize,
    origin_y: usize,
    end_y: usize,
}

impl CdefPlaneGeometry {
    fn block_count(
        self,
        r_start: usize,
        r_end: usize,
        mi_cols: usize,
        sub_x: usize,
        sub_y: usize,
    ) -> Option<usize> {
        let block_width = 8usize.checked_shr(u32::try_from(sub_x).ok()?)?;
        let block_height = 8usize.checked_shr(u32::try_from(sub_y).ok()?)?;
        let columns = mi_cols.div_ceil(STEP4);
        let rows = r_end.checked_sub(r_start)?.div_ceil(STEP4);
        let expected_origin = r_start.checked_mul(MI_SIZE)?.checked_shr(sub_y as u32)?;
        let expected_end = expected_origin
            .checked_add(rows.checked_mul(block_height)?)?
            .min(self.frame_height);
        (self.width > 0
            && self.origin_y == expected_origin
            && self.end_y == expected_end
            && columns == self.width.div_ceil(block_width)
            && rows == (self.end_y - self.origin_y).div_ceil(block_height))
        .then(|| rows.checked_mul(columns))?
    }
}

/// Whether § 7.18 leaves the luma and the chroma planes of the stripe on
/// luma rows `luma_rows` as deblocked: each unit is off, has zero strengths
/// for them, or has only skipped 8x8 blocks.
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
    if !r_start.is_multiple_of(STEP4)
        || skip_grid.is_some_and(|grid| !grid.fits((mi_rows, mi_cols)))
    {
        return [false; 2];
    }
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

fn cdef_params_guarantee_write(params: CdefFrameParams, plane: PlaneId) -> bool {
    match plane {
        PlaneId::Y => params.y_pri != 0 || params.y_sec != 0,
        PlaneId::U | PlaneId::V => params.uv_pri != 0 || params.uv_sec != 0,
    }
}

impl CdefBlockLookup<'_> {
    /// The context of the 8x8 block at `(r, c)`, given its 64x64 unit's
    /// strength set (`None` when the unit's strength index is out of range)
    /// and the MI span of its tile row.
    #[expect(clippy::inline_always, reason = "measured CDEF per-block hot path")]
    #[inline(always)]
    fn at(
        &self,
        r: usize,
        c: usize,
        params: Option<CdefFrameParams>,
        (mi_row_start, mi_rows): (usize, usize),
    ) -> Result<Option<CdefBlockCtx>, CdefError> {
        let Some(planes) = self.block_planes(r, c)? else {
            return Ok(None);
        };
        let params = params.ok_or(CdefError::Geometry)?;
        let (mi_col_start, mi_cols) = tile_span(self.tile_col_starts, c, self.mi_cols);
        Ok(Some(CdefBlockCtx {
            r,
            c,
            mi_row_start,
            mi_col_start,
            params,
            coeff_shift: self.coeff_shift,
            mi_rows,
            mi_cols,
            sub_x: self.sub_x,
            sub_y: self.sub_y,
            luma_lossless: !planes.luma,
            chroma_lossless: !planes.chroma,
            fill_flat: self.fill_flat,
        }))
    }

    /// The planes § 7.18.1 filters in the 8x8 block at `(r, c)`, or `None`
    /// when it filters none of them.
    #[expect(clippy::inline_always, reason = "measured CDEF per-block hot path")]
    #[inline(always)]
    fn block_planes(&self, r: usize, c: usize) -> Result<Option<CdefSegmentBlock>, CdefError> {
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
        if luma_lossless && (!self.has_chroma || chroma_lossless) {
            return Ok(None);
        }
        Ok(Some(CdefSegmentBlock {
            luma: !luma_lossless,
            chroma: !chroma_lossless,
        }))
    }

    /// [`CdefBlockLookup::block_planes`] of the blocks of the segment at
    /// `(r, c)`, all skipped ones left with no plane; one skip-grid read
    /// when the segment lies inside the grid and no block is lossless.
    fn segment_planes(
        &self,
        r: usize,
        c: usize,
    ) -> Result<[CdefSegmentBlock; CDEF_SEGMENT_BLOCKS], CdefError> {
        let filtered = CdefSegmentBlock {
            luma: true,
            chroma: true,
        };
        if self.lossless_grid.is_none() {
            let skipped = match self.skip_grid {
                None => Some([false; CDEF_SEGMENT_BLOCKS]),
                Some(grid) => grid.segment_skipped(r, c),
            };
            if let Some(skipped) = skipped {
                return Ok(skipped.map(|skipped| {
                    if skipped {
                        CdefSegmentBlock::default()
                    } else {
                        filtered
                    }
                }));
            }
        }
        let mut blocks = [CdefSegmentBlock::default(); CDEF_SEGMENT_BLOCKS];
        for (block, planes) in blocks.iter_mut().enumerate() {
            if let Some(filtered) = self.block_planes(r, c + STEP4 * block)? {
                *planes = filtered;
            }
        }
        Ok(blocks)
    }
}

/// The unit strengths `params` of a stream with `coeff_shift` and chroma
/// subsampling `(sub_x, sub_y)`.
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

/// The [`CdefUnitFilters`] of the first strength sets of `strengths`.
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

/// A whole copy of the deblocked stripe for a plane CDEF does not filter or
/// whose geometry is not the stripe's, else [`copy_unfiltered_blocks`].
fn cdef_initializations(
    lookup: Option<&CdefBlockLookup<'_>>,
    geometry: [Option<CdefPlaneGeometry>; 3],
    luma_rows: (usize, usize),
) -> [StripeInitialization; 3] {
    let Some(lookup) = lookup else {
        return [StripeInitialization::CopyAll; 3];
    };
    let r_start = luma_rows.0 / MI_SIZE;
    let r_end = luma_rows.1.div_ceil(MI_SIZE).min(lookup.mi_rows);
    core::array::from_fn(|index| {
        let (sub_x, sub_y) = if index == 0 {
            (0, 0)
        } else {
            (lookup.sub_x, lookup.sub_y)
        };
        if geometry[index]
            .and_then(|geometry| geometry.block_count(r_start, r_end, lookup.mi_cols, sub_x, sub_y))
            .is_some()
        {
            StripeInitialization::Partial
        } else {
            StripeInitialization::CopyAll
        }
    })
}

/// Copies into `output` the deblocked samples of the 8x8 blocks of MI rows
/// `r_start..r_end` that § 7.18 may leave as they are in `plane`: blocks of
/// units whose strengths do not guarantee a write, all-skipped blocks and
/// lossless blocks. Adjacent blocks copy as one span per row.
fn copy_unfiltered_blocks<T: ReconSample>(
    lookup: &CdefBlockLookup<'_>,
    plane: PlaneId,
    source: FramePlane<'_, T>,
    output: &mut StripePlane<T>,
    (r_start, r_end): (usize, usize),
) -> Result<(), CdefError> {
    let (sub_x, sub_y) = if plane == PlaneId::Y {
        (0, 0)
    } else {
        (lookup.sub_x, lookup.sub_y)
    };
    let mi_cols = lookup.mi_cols;
    let (width, end_y) = (output.width(), output.end_y().ok_or(CdefError::Geometry)?);
    let per_block = lookup.skip_grid.is_some() || lookup.lossless_grid.is_some();
    let mut r = r_start;
    while r < r_end {
        let next = if per_block {
            r + STEP4
        } else {
            ((r / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI).min(r_end)
        };
        let rows = (
            (r * MI_SIZE) >> sub_y,
            ((next * MI_SIZE) >> sub_y).min(end_y),
        );
        let mut run = None;
        let mut mark = |kept: bool, c: usize| match (kept, run) {
            (true, None) => {
                run = Some(c);
                Ok(())
            }
            (false, Some(start)) => {
                run = None;
                let columns = (
                    (start * MI_SIZE) >> sub_x,
                    ((c * MI_SIZE) >> sub_x).min(width),
                );
                output
                    .copy_columns_from(source, rows, columns)
                    .ok_or(CdefError::Workspace)
            }
            _ => Ok(()),
        };
        let mut c = 0;
        while c < mi_cols {
            let unit_end = ((c / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI).min(mi_cols);
            let written = lookup
                .grid
                .strength_for_mi(r, c)?
                .and_then(|index| lookup.strengths.get(index))
                .is_some_and(|&params| cdef_params_guarantee_write(params, plane));
            if !written || !per_block {
                mark(!written, c)?;
                c = unit_end;
                continue;
            }
            while c < unit_end {
                let lossless = lookup.lossless_grid.is_some_and(|grid| match plane {
                    PlaneId::Y => grid.cdef_luma_lossless(r, c),
                    PlaneId::U | PlaneId::V => grid.cdef_chroma_lossless(r, c),
                });
                let skipped = match lookup.skip_grid {
                    Some(grid) => grid.all_skipped_8x8(r, c)?,
                    None => false,
                };
                mark(skipped || lossless, c)?;
                c += STEP4;
            }
        }
        mark(false, mi_cols)?;
        r = next;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn cdef_stripe<'a, T: ReconSample>(
    backend: SimdBackend,
    deblocked: DeblockedPlanes<'a, T>,
    strengths: Option<&[CdefFrameParams]>,
    grid: Option<&CdefUnitGrid>,
    skip_grid: Option<&CdefSkipGrid>,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    mi_size: (usize, usize),
    subsampling: (usize, usize),
    bit_depth: BitDepth,
    tile_starts: Option<(&[u32], &[u32])>,
    luma_start: usize,
    luma_end: usize,
) -> Result<CdefFrame<'a, T>, CdefError> {
    cdef_stripe_into(
        backend,
        deblocked,
        strengths,
        &cdef_units(
            strengths.unwrap_or_default(),
            u32::from(bit_depth.bits()) - 8,
            subsampling,
        ),
        grid,
        skip_grid,
        lossless_grid,
        mi_size,
        subsampling,
        bit_depth,
        tile_starts,
        luma_start,
        luma_end,
        None,
        true,
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn cdef_stripe_into<'a, T: ReconSample>(
    backend: SimdBackend,
    deblocked: DeblockedPlanes<'a, T>,
    strengths: Option<&[CdefFrameParams]>,
    units: &[Option<CdefUnitFilters>; 8],
    grid: Option<&CdefUnitGrid>,
    skip_grid: Option<&CdefSkipGrid>,
    lossless_grid: Option<&crate::filters::lossless::LosslessBlockGrid>,
    mi_size: (usize, usize),
    subsampling: (usize, usize),
    bit_depth: BitDepth,
    tile_starts: Option<(&[u32], &[u32])>,
    luma_start: usize,
    luma_end: usize,
    mut target: Option<crate::pipeline::frame_progress::DirectStripeTarget<T>>,
    luma_output: bool,
) -> Result<CdefFrame<'a, T>, CdefError> {
    let (mi_rows, mi_cols) = mi_size;
    if luma_start >= luma_end
        || !luma_start.is_multiple_of(STEP4 * MI_SIZE)
        || skip_grid.is_some_and(|grid| !grid.fits(mi_size))
    {
        return Err(CdefError::Geometry);
    }
    let coeff_shift = u32::from(bit_depth.bits()) - 8;
    let (sub_x, sub_y) = subsampling;
    let has_chroma = deblocked.u.is_some();
    let deblocked_y = deblocked.y;
    let (deblocked_u, deblocked_v) = if has_chroma {
        (
            Some(deblocked.u.ok_or(CdefError::Workspace)?),
            Some(deblocked.v.ok_or(CdefError::Workspace)?),
        )
    } else {
        (None, None)
    };
    let chroma_start = luma_start >> sub_y;
    let chroma_end = luma_end.div_ceil(1usize << sub_y);
    let mut lookup = if let (Some(strengths), Some(grid)) = (strengths, grid) {
        Some(CdefBlockLookup {
            strengths,
            grid,
            tile_row_starts: tile_starts.map(|(rows, _)| rows),
            tile_col_starts: tile_starts.map(|(_, cols)| cols),
            skip_grid,
            lossless_grid,
            mi_rows,
            mi_cols,
            sub_x,
            sub_y,
            has_chroma,
            coeff_shift,
            fill_flat: [true; 3],
            units,
        })
    } else {
        None
    };
    let geometry = [
        Some(CdefPlaneGeometry {
            width: deblocked_y.width(),
            frame_height: deblocked_y.frame_height(),
            origin_y: luma_start,
            end_y: luma_end,
        }),
        deblocked_u.map(|plane| CdefPlaneGeometry {
            width: plane.width(),
            frame_height: plane.frame_height(),
            origin_y: chroma_start,
            end_y: chroma_end,
        }),
        deblocked_v.map(|plane| CdefPlaneGeometry {
            width: plane.width(),
            frame_height: plane.frame_height(),
            origin_y: chroma_start,
            end_y: chroma_end,
        }),
    ];
    let mut initializations =
        cdef_initializations(lookup.as_ref(), geometry, (luma_start, luma_end));
    let mut fill_flat = initializations.map(|init| init != StripeInitialization::CopyAll);
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        if target
            .as_ref()
            .and_then(|target| target.get(plane))
            .is_some_and(crate::pipeline::frame_progress::DirectPlaneTarget::holds_deblocked)
        {
            initializations[plane.index()] = StripeInitialization::FullyOverwritten;
            fill_flat[plane.index()] = false;
        }
    }
    fill_flat[PlaneId::Y.index()] &= luma_output;
    if let Some(lookup) = lookup.as_mut() {
        lookup.fill_flat = fill_flat;
    }
    if luma_output {
        StripePlane::preflight_copy_from_into(
            deblocked_y,
            luma_start,
            luma_end,
            target.as_ref().and_then(|target| target.get(PlaneId::Y)),
            initializations[PlaneId::Y.index()],
        )
        .map_err(CdefError::from)?;
    }
    if let (Some(u), Some(v)) = (deblocked_u, deblocked_v) {
        StripePlane::preflight_copy_from_into(
            u,
            chroma_start,
            chroma_end,
            target.as_ref().and_then(|target| target.get(PlaneId::U)),
            initializations[PlaneId::U.index()],
        )
        .map_err(|error| CdefError::from(error.for_plane(PlaneId::U)))?;
        StripePlane::preflight_copy_from_into(
            v,
            chroma_start,
            chroma_end,
            target.as_ref().and_then(|target| target.get(PlaneId::V)),
            initializations[PlaneId::V.index()],
        )
        .map_err(|error| CdefError::from(error.for_plane(PlaneId::V)))?;
    }
    let filtered_y = if luma_output {
        StripePlane::copy_from_into(
            deblocked_y,
            luma_start,
            luma_end,
            target.as_mut().and_then(|target| target.take(PlaneId::Y)),
            initializations[PlaneId::Y.index()],
        )
        .map_err(CdefError::from)?
    } else {
        StripePlane::from_samples(
            deblocked_y.width(),
            deblocked_y.frame_height(),
            luma_start,
            Vec::new(),
        )
        .ok_or(CdefError::Geometry)?
    };
    let filtered_u = deblocked_u
        .map(|u| {
            StripePlane::copy_from_into(
                u,
                chroma_start,
                chroma_end,
                target.as_mut().and_then(|target| target.take(PlaneId::U)),
                initializations[PlaneId::U.index()],
            )
            .map_err(|error| CdefError::from(error.for_plane(PlaneId::U)))
        })
        .transpose()?;
    let filtered_v = deblocked_v
        .map(|v| {
            StripePlane::copy_from_into(
                v,
                chroma_start,
                chroma_end,
                target.as_mut().and_then(|target| target.take(PlaneId::V)),
                initializations[PlaneId::V.index()],
            )
            .map_err(|error| CdefError::from(error.for_plane(PlaneId::V)))
        })
        .transpose()?;
    let mut frame = CdefFrame {
        deblocked_y,
        deblocked_u,
        deblocked_v,
        filtered_y,
        filtered_u,
        filtered_v,
    };
    if let Some(lookup) = lookup.as_ref() {
        let mut r = luma_start / MI_SIZE;
        let r_end = luma_end.div_ceil(MI_SIZE).min(mi_rows);
        let planes = [
            luma_output.then_some((frame.deblocked_y, &mut frame.filtered_y)),
            frame.deblocked_u.zip(frame.filtered_u.as_mut()),
            frame.deblocked_v.zip(frame.filtered_v.as_mut()),
        ];
        for (index, planes) in planes.into_iter().enumerate() {
            if let Some((source, output)) = planes
                && initializations[index] == StripeInitialization::Partial
            {
                let plane = [PlaneId::Y, PlaneId::U, PlaneId::V][index];
                copy_unfiltered_blocks(lookup, plane, source, output, (r, r_end))?;
            }
        }
        crate::support::reusable_scratch::with_reusable_scratch(
            &CDEF_STRIPE_SCRATCH,
            |scratch| -> Result<(), CdefError> {
                let CdefStripeScratch { pad, segment } = scratch;
                while r < r_end {
                    let y = r * MI_SIZE;
                    let reach = |plane: FramePlane<'a, T>, sub: usize| {
                        let top = (y >> sub).saturating_sub(CDEF_TAP_REACH);
                        plane.covering(top, ((y + 8) >> sub) + CDEF_TAP_REACH)
                    };
                    let whole_y = reach(frame.deblocked_y, 0);
                    let whole_u = frame.deblocked_u.map(|plane| reach(plane, sub_y));
                    let whole_v = frame.deblocked_v.map(|plane| reach(plane, sub_y));
                    let row_span = tile_span(lookup.tile_row_starts, r, mi_rows);
                    let y_seg_interior = y >= row_span.0 * MI_SIZE + CDEF_TAP_REACH
                        && y >= whole_y.origin_y() + CDEF_TAP_REACH
                        && y + 8 + CDEF_TAP_REACH
                            <= (row_span.1 * MI_SIZE)
                                .min(whole_y.frame_height())
                                .min(whole_y.end_y());
                    let mut c = 0;
                    while c < mi_cols {
                        let unit_end = (c / CDEF_UNIT_MI + 1) * CDEF_UNIT_MI;
                        let Some(strength_index) = lookup.grid.strength_for_mi(r, c)? else {
                            c = unit_end;
                            continue;
                        };
                        let params = lookup.strengths.get(strength_index).copied();
                        if let Some(params) = params
                            && unit_end <= mi_cols
                        {
                            let all_zero_strengths = params.y_pri == 0
                                && params.y_sec == 0
                                && (whole_u.is_none()
                                    || whole_v.is_none()
                                    || (params.uv_pri == 0 && params.uv_sec == 0));
                            if all_zero_strengths {
                                c = unit_end;
                                continue;
                            }
                            if y_seg_interior
                                && c > 0
                                && let Some(values) = flat_segment(
                                    backend,
                                    lookup,
                                    params,
                                    (r, c),
                                    row_span,
                                    whole_y,
                                    whole_u,
                                    whole_v,
                                )
                            {
                                fill_flat_segment(&mut frame, lookup, (r, c), values)?;
                                c = unit_end;
                                continue;
                            }
                        }
                        while c < unit_end.min(mi_cols) {
                            if y_seg_interior
                                && c > 0
                                && c.is_multiple_of(SEGMENT_MI)
                                && (c + SEGMENT_MI) * MI_SIZE + CDEF_TAP_REACH <= whole_y.width()
                                && let Some(params) = params
                                && cdef_segment(
                                    backend,
                                    lookup,
                                    (params, strength_index),
                                    (r, c),
                                    row_span,
                                    segment,
                                    (whole_y, whole_u, whole_v),
                                    &mut frame,
                                )?
                            {
                                c += SEGMENT_MI;
                                continue;
                            }
                            if let Some(ctx) = lookup.at(r, c, params, row_span)? {
                                compute_cdef_block::<T>(
                                    backend,
                                    &ctx,
                                    pad,
                                    whole_y,
                                    whole_u,
                                    whole_v,
                                    &mut frame.filtered_y,
                                    frame.filtered_u.as_mut(),
                                    frame.filtered_v.as_mut(),
                                )?;
                            }
                            c += STEP4;
                        }
                    }
                    r += STEP4;
                }
                Ok(())
            },
        )?;
    }
    Ok(frame)
}

/// The value each plane the unit's strengths filter holds over the 64x8 luma
/// segment at `(r, c)` and its tap reach, or `None` unless each such plane is
/// interior and flat. § 7.18.3 filters a flat interior block to itself, since
/// `constrain(0)` is 0 for every strength and direction.
#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn flat_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefBlockLookup<'_>,
    params: CdefFrameParams,
    (r, c): (usize, usize),
    (row_start, row_end): (usize, usize),
    y_plane: FramePlane<'_, S>,
    u_plane: Option<FramePlane<'_, S>>,
    v_plane: Option<FramePlane<'_, S>>,
) -> Option<[Option<u16>; 3]> {
    let luma = params.y_pri != 0 || params.y_sec != 0;
    let chroma = u_plane
        .zip(v_plane)
        .filter(|_| params.uv_pri != 0 || params.uv_sec != 0);
    if !luma && chroma.is_none() {
        return Some([None; 3]);
    }
    if cfg!(target_arch = "x86_64") && luma && S::u8_slice(&[]).is_some() {
        let x = c * MI_SIZE;
        let row = S::u8_slice(y_plane.row(r * MI_SIZE)?)?;
        let first = *row.get(x)?;
        if first != *row.get(x + 63)? || first != *row.get(x + 32)? {
            return None;
        }
    }
    let (col_start, col_end) = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
    let start = (col_start * MI_SIZE, row_start * MI_SIZE);
    let end = (col_end * MI_SIZE, row_end * MI_SIZE);
    let origin = (c * MI_SIZE, r * MI_SIZE);
    let mut values = [None; 3];
    if luma {
        values[0] = Some(flat_window::<S, 64, 8>(
            backend, y_plane, origin, start, end,
        )?);
    }
    if let Some((u_plane, v_plane)) = chroma {
        if (lookup.sub_x, lookup.sub_y) != (1, 1) {
            return None;
        }
        let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
        let (origin, start, end) = (half(origin), half(start), half(end));
        values[1] = Some(flat_window::<S, 32, 4>(
            backend, u_plane, origin, start, end,
        )?);
        values[2] = Some(flat_window::<S, 32, 4>(
            backend, v_plane, origin, start, end,
        )?);
    }
    Some(values)
}

/// The top-left sample of the `w`x`h` region at `(x, y)` with its tap reach,
/// provided that reach lies inside the tile bounds `start..end`, the plane
/// and its deblocked window.
fn reach_origin<S: ReconSample>(
    plane: FramePlane<'_, S>,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    start: (usize, usize),
    end: (usize, usize),
) -> Option<(usize, usize)> {
    (x >= start.0 + CDEF_TAP_REACH
        && y >= start.1 + CDEF_TAP_REACH
        && y >= plane.origin_y() + CDEF_TAP_REACH
        && x + w + CDEF_TAP_REACH <= end.0.min(plane.width())
        && y + h + CDEF_TAP_REACH <= end.1.min(plane.frame_height()).min(plane.end_y()))
    .then(|| (x - CDEF_TAP_REACH, y - CDEF_TAP_REACH))
}

/// The one value `plane` holds over the `W`x`H` region at `origin` and its tap
/// reach, provided [`reach_origin`] admits that reach.
fn flat_window<S: ReconSample, const W: usize, const H: usize>(
    backend: SimdBackend,
    plane: FramePlane<'_, S>,
    origin: (usize, usize),
    start: (usize, usize),
    end: (usize, usize),
) -> Option<u16> {
    let (left, top) = reach_origin(plane, origin, (W, H), start, end)?;
    let stride = plane.stride();
    let width = W + 2 * CDEF_TAP_REACH;
    let first = (top - plane.origin_y())
        .checked_mul(stride)?
        .checked_add(left)?;
    let end = (H + 2 * CDEF_TAP_REACH - 1)
        .checked_mul(stride)?
        .checked_add(first)?
        .checked_add(width)?;
    let window = plane.samples().get(first..end)?;
    let value = window.first()?.to_u16();
    for row in window.chunks(stride) {
        let samples = row.get(..width)?;
        if holds_value(backend, samples, value) != Some(true) {
            return None;
        }
    }
    Some(value)
}

/// Whether every one of `samples` is `value`, or `None` when they are fewer
/// than 16.
#[inline]
pub(crate) fn holds_value<S: ReconSample>(
    backend: SimdBackend,
    samples: &[S],
    value: u16,
) -> Option<bool> {
    match (S::u16_slice(samples), S::u8_slice(samples)) {
        (Some(samples), _) => splot_core::with_simd!(backend, simd => {
            let value = u16x16::splat(simd, value);
            chunks_repeat(samples, |lanes| u16x16::load_array_ref(simd, lanes) ^ value)
                .map(|diff| !simd.any_true_mask16x16(diff.simd_ne(u16x16::splat(simd, 0))))
        }),
        (_, Some(samples)) => {
            let Ok(value) = u8::try_from(value) else {
                return (samples.len() >= 16).then_some(false);
            };
            splot_core::with_simd!(backend, simd => {
                let value = u8x16::splat(simd, value);
                chunks_repeat(samples, |lanes| u8x16::load_array_ref(simd, lanes) ^ value)
                    .map(|diff| !simd.any_true_mask8x16(diff.simd_ne(u8x16::splat(simd, 0))))
            })
        }
        _ => None,
    }
}

/// The bitwise or of `diff` over every 16-sample chunk of `samples`, or
/// `None` when it is shorter than 16; the last chunk overlaps the one
/// before it.
#[expect(clippy::inline_always, reason = "measured CDEF and LR flat checks")]
#[inline(always)]
fn chunks_repeat<T, V: core::ops::BitOr<Output = V>>(
    samples: &[T],
    diff: impl Fn(&[T; 16]) -> V,
) -> Option<V> {
    let last = samples.last_chunk::<16>()?;
    Some(
        samples[..samples.len() - 1]
            .as_chunks::<16>()
            .0
            .iter()
            .fold(diff(last), |acc, chunk| acc | diff(chunk)),
    )
}

/// Writes a flat segment's values into the planes `lookup.fill_flat` marks.
fn fill_flat_segment<T: ReconSample>(
    frame: &mut CdefFrame<'_, T>,
    lookup: &CdefBlockLookup<'_>,
    (r, c): (usize, usize),
    values: [Option<u16>; 3],
) -> Result<(), CdefError> {
    let planes = [
        Some(&mut frame.filtered_y),
        frame.filtered_u.as_mut(),
        frame.filtered_v.as_mut(),
    ];
    for (index, plane) in planes.into_iter().enumerate() {
        let (Some(value), true, Some(plane)) = (values[index], lookup.fill_flat[index], plane)
        else {
            continue;
        };
        let (sx, sy) = if index == 0 {
            (0, 0)
        } else {
            (lookup.sub_x, lookup.sub_y)
        };
        let width = CDEF_UNIT_MI * MI_SIZE;
        fill_rect(
            plane,
            (c * MI_SIZE) >> sx,
            (r * MI_SIZE) >> sy,
            width >> sx,
            8 >> sy,
            value,
        )?;
    }
    Ok(())
}

/// Whether each of the `PLANES` interleaved planes of the `ROWS` x `WIDTH`-lane
/// window of `pad`, rows `STRIDE` lanes apart, holds one value. A flat block
/// filters to itself (§ 7.18.3), and on a flat luma block every § 7.18.2
/// direction cost is equal, so the search gives direction 0 and variance 0.
/// Callers check only high-bit-depth blocks: on 8-bit streams the check cost
/// more than it saved.
fn window_flat<
    const STRIDE: usize,
    const ROWS: usize,
    const WIDTH: usize,
    const PLANES: usize,
    const AREA: usize,
>(
    backend: SimdBackend,
    pad: &[u16; AREA],
) -> bool {
    let last = (ROWS - 1) * STRIDE;
    if pad[last + WIDTH - PLANES..last + WIDTH] != pad[..PLANES]
        || pad[last..last + PLANES] != pad[WIDTH - PLANES..WIDTH]
    {
        return false;
    }
    let lanes: [u16; 16] = core::array::from_fn(|lane| pad[lane % PLANES]);
    let width: [u16; 16] = core::array::from_fn(|lane| if lane < WIDTH { u16::MAX } else { 0 });
    splot_core::with_simd!(backend, simd => {
        let lanes = u16x16::from_slice(simd, &lanes);
        let diff = (0..ROWS).fold(u16x16::splat(simd, 0), |diff, row| {
            diff | (u16x16::from_slice(simd, &pad[row * STRIDE..row * STRIDE + 16]) ^ lanes)
        });
        (diff & u16x16::from_slice(simd, &width)).simd_eq(u16x16::splat(simd, 0)).all_true()
    })
}

fn fill_rect<T: ReconSample>(
    plane: &mut StripePlane<T>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    value: u16,
) -> Result<(), CdefError> {
    let value = T::try_from_u16(value).map_err(|_| CdefError::Workspace)?;
    let rect = PlaneRect::new(x, y, w, h).map_err(|_| CdefError::Geometry)?;
    let (samples, stride) = plane.rect_mut(rect).ok_or(CdefError::Workspace)?;
    for row in samples.chunks_mut(stride) {
        row.get_mut(..w).ok_or(CdefError::Workspace)?.fill(value);
    }
    Ok(())
}

/// The deblocked luma, U and V rows one CDEF block row reads.
type DeblockedRows<'a, S> = (
    FramePlane<'a, S>,
    Option<FramePlane<'a, S>>,
    Option<FramePlane<'a, S>>,
);

/// One row segment's gathered luma taps and interleaved chroma-pair taps.
#[derive(Default)]
struct CdefSegmentScratch {
    luma: CdefLumaSegment,
    pair: CdefPairSegment,
}

/// Reusable per-thread scratch for [`cdef_stripe_into`].
struct CdefStripeScratch {
    pad: [u16; CDEF_PADDED_AREA],
    segment: CdefSegmentScratch,
}

impl Default for CdefStripeScratch {
    fn default() -> Self {
        Self {
            pad: [0u16; CDEF_PADDED_AREA],
            segment: CdefSegmentScratch::default(),
        }
    }
}

thread_local! {
    static CDEF_STRIPE_SCRATCH: core::cell::RefCell<CdefStripeScratch> =
        core::cell::RefCell::new(CdefStripeScratch::default());
}

/// CDEF over the `CDEF_SEGMENT_BLOCKS` blocks of the row segment at `(r, c)`
/// with one gather per plane. Returns `false`, having written nothing, when a
/// plane's tap reach is not interior, the planes hold neither `u16` nor `u8` samples, or chroma is
/// not 4:2:0; the caller then takes the per-block path.
#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn cdef_segment<S: ReconSample>(
    backend: SimdBackend,
    lookup: &CdefBlockLookup<'_>,
    (params, strength_index): (CdefFrameParams, usize),
    (r, c): (usize, usize),
    row_span: (usize, usize),
    scratch: &mut CdefSegmentScratch,
    (y_plane, u_plane, v_plane): DeblockedRows<'_, S>,
    frame: &mut CdefFrame<'_, S>,
) -> Result<bool, CdefError> {
    let luma_used = params.y_pri != 0 || params.y_sec != 0 || params.uv_pri != 0;
    let chroma_used = params.uv_pri != 0 || params.uv_sec != 0;
    let y_samples = y_plane.samples();
    if S::u16_slice(y_samples).is_none() && S::u8_slice(y_samples).is_none() {
        return Ok(false);
    }
    let (col_start, col_end) = tile_span(lookup.tile_col_starts, c, lookup.mi_cols);
    let start = (col_start * MI_SIZE, row_span.0 * MI_SIZE);
    let end = (col_end * MI_SIZE, row_span.1 * MI_SIZE);
    let origin = (c * MI_SIZE, r * MI_SIZE);
    let width = 8 * CDEF_SEGMENT_BLOCKS;
    let Some((left, top)) = reach_origin(y_plane, origin, (width, 8), start, end) else {
        return Ok(false);
    };
    let chroma = match (u_plane, v_plane) {
        (Some(u_plane), Some(v_plane)) if chroma_used => {
            let half = |(x, y): (usize, usize)| (x >> 1, y >> 1);
            let window = reach_origin(
                u_plane,
                half(origin),
                (width / 2, 4),
                half(start),
                half(end),
            );
            let (u, v) = (u_plane.samples(), v_plane.samples());
            let ((1, 1), true, Some((left, top))) = (
                (lookup.sub_x, lookup.sub_y),
                u_plane.stride() == v_plane.stride(),
                window,
            ) else {
                return Ok(false);
            };
            let origin = (
                left + CDEF_TAP_REACH,
                top + CDEF_TAP_REACH - u_plane.origin_y(),
            );
            Some((u, v, u_plane.width(), u_plane.stride(), origin))
        }
        _ => None,
    };
    let luma_origin = (
        left + CDEF_TAP_REACH,
        top + CDEF_TAP_REACH - y_plane.origin_y(),
    );
    let Some(Some(unit)) = lookup.units.get(strength_index) else {
        return Ok(false);
    };
    let blocks = lookup.segment_planes(r, c)?;
    if blocks.iter().all(|block| !block.luma && !block.chroma) {
        return Ok(true);
    }
    let luma_bytes = unit.luma_bytes_suffice();
    if luma_used {
        let (width, stride) = (y_plane.width(), y_plane.stride());
        let gathered = match (S::u16_slice(y_samples), S::u8_slice(y_samples)) {
            (Some(y), _) => scratch
                .luma
                .gather_with(backend, y, width, stride, luma_origin),
            (_, Some(y)) if luma_bytes => {
                scratch
                    .luma
                    .gather_bytes_with(backend, y, width, stride, luma_origin)
            }
            (_, Some(y)) => scratch
                .luma
                .gather_with(backend, y, width, stride, luma_origin),
            _ => false,
        };
        if !gathered {
            return Err(CdefError::Workspace);
        }
    }
    if let Some((u, v, width, stride, origin)) = chroma {
        let gathered = match (
            S::u16_slice(u),
            S::u16_slice(v),
            S::u8_slice(u),
            S::u8_slice(v),
        ) {
            (Some(u), Some(v), _, _) => scratch
                .pair
                .gather_with(backend, u, v, width, stride, origin),
            (_, _, Some(u), Some(v)) if unit.chroma_bytes_suffice() => scratch
                .pair
                .gather_bytes_with(backend, u, v, width, stride, origin),
            (_, _, Some(u), Some(v)) => scratch
                .pair
                .gather_with(backend, u, v, width, stride, origin),
            _ => false,
        };
        if !gathered {
            return Err(CdefError::Workspace);
        }
    }
    let (x0, y0) = origin;
    let mut discarded;
    let luma_rows = if frame.filtered_y.samples().is_empty() {
        discarded = [S::default(); 8 * 8 * CDEF_SEGMENT_BLOCKS];
        (&mut discarded[..], width)
    } else {
        plane_rows(&mut frame.filtered_y, (x0, y0), width)?
    };
    let chroma_rows = match (chroma, frame.filtered_u.as_mut(), frame.filtered_v.as_mut()) {
        (Some(_), Some(u), Some(v)) => Some([
            plane_rows(u, (x0 >> 1, y0 >> 1), width / 2)?,
            plane_rows(v, (x0 >> 1, y0 >> 1), width / 2)?,
        ]),
        (Some(_), _, _) => return Err(CdefError::Workspace),
        _ => None,
    };
    let chroma = chroma_rows.map(|planes| (&scratch.pair, planes));
    if !cdef_filter_segment_with(
        backend,
        &scratch.luma,
        unit,
        blocks,
        lookup.fill_flat,
        (luma_rows, chroma),
    ) {
        return Err(CdefError::Workspace);
    }
    Ok(true)
}

/// Output samples from `(x, y)` on. [`cdef_filter_segment`] checks their
/// vertical extent before writing.
fn plane_rows<T: ReconSample>(
    plane: &mut StripePlane<T>,
    (x, y): (usize, usize),
    width: usize,
) -> Result<(&mut [T], usize), CdefError> {
    let stride = plane.stride();
    if x.checked_add(width).is_none_or(|end| end > plane.width()) {
        return Err(CdefError::Workspace);
    }
    let start = y
        .checked_sub(plane.origin_y())
        .and_then(|row| row.checked_mul(stride))
        .and_then(|row| row.checked_add(x))
        .ok_or(CdefError::Workspace)?;
    let rows = plane
        .samples_mut()
        .get_mut(start..)
        .ok_or(CdefError::Workspace)?;
    Ok((rows, stride))
}

/// The § 7.18.1 luma and chroma filters of the block at `ctx`, given its
/// § 7.18.2 direction and variance.
fn block_filters(ctx: &CdefBlockCtx, y_dir: usize, var: i32) -> [CdefBlockFilter; 2] {
    cdef_strengths(ctx.params, ctx.coeff_shift, (ctx.sub_x, ctx.sub_y)).filters(y_dir, var)
}

struct CdefBlockCtx {
    r: usize,
    c: usize,
    mi_row_start: usize,
    mi_col_start: usize,
    params: CdefFrameParams,
    coeff_shift: u32,
    mi_rows: usize,
    mi_cols: usize,
    sub_x: usize,
    sub_y: usize,
    luma_lossless: bool,
    chroma_lossless: bool,
    fill_flat: [bool; 3],
}

#[expect(clippy::too_many_arguments)]
fn compute_cdef_block<S: ReconSample>(
    backend: SimdBackend,
    ctx: &CdefBlockCtx,
    pad: &mut [u16; CDEF_PADDED_AREA],
    luma_snap: FramePlane<'_, S>,
    u_snap: Option<FramePlane<'_, S>>,
    v_snap: Option<FramePlane<'_, S>>,
    filtered_y: &mut StripePlane<S>,
    filtered_u: Option<&mut StripePlane<S>>,
    filtered_v: Option<&mut StripePlane<S>>,
) -> Result<(), CdefError> {
    let x0 = ctx.c << MI_SIZE_LOG2;
    let y0 = ctx.r << MI_SIZE_LOG2;
    let block_w = 8.min(luma_snap.width().saturating_sub(x0));
    let block_h = 8.min(luma_snap.frame_height().saturating_sub(y0));
    if block_w == 0 || block_h == 0 {
        return Ok(());
    }
    let pri_base = ctx.params.y_pri << ctx.coeff_shift;
    let sec_str = ctx.params.y_sec << ctx.coeff_shift;
    let uv_pri = ctx.params.uv_pri << ctx.coeff_shift;
    let uv_sec = ctx.params.uv_sec << ctx.coeff_shift;

    let luma_inside_x = (ctx.mi_cols * MI_SIZE).min(luma_snap.width());
    let luma_inside_y = (ctx.mi_rows * MI_SIZE).min(luma_snap.frame_height());
    let luma_start_x = ctx.mi_col_start * MI_SIZE;
    let luma_start_y = ctx.mi_row_start * MI_SIZE;
    let luma_interior = x0 >= luma_start_x + CDEF_TAP_REACH
        && y0 >= luma_start_y + CDEF_TAP_REACH
        && x0 + block_w - 1 + CDEF_TAP_REACH < luma_inside_x
        && y0 + block_h - 1 + CDEF_TAP_REACH < luma_inside_y;
    let luma_active = !ctx.luma_lossless && (sec_str != 0 || pri_base != 0);
    let luma_pad_ready = luma_interior && luma_active;
    let luma_boundary_ready = !luma_interior
        && luma_active
        && block_w == 8
        && block_h == 8
        && x0 >= luma_start_x
        && y0 >= luma_start_y
        && x0 + 8 <= luma_inside_x
        && y0 + 8 <= luma_inside_y;
    let mut luma_flat = false;
    if luma_pad_ready {
        gather_interior_pad(luma_snap, pad, x0, y0, block_w, block_h)?;
        luma_flat = S::MAX_VALUE > u16::from(u8::MAX)
            && ctx.coeff_shift > 0
            && window_flat::<CDEF_PADDED_SIDE, 12, 12, 1, CDEF_PADDED_AREA>(backend, pad);
    } else if luma_boundary_ready {
        gather_boundary_pad(
            luma_snap,
            pad,
            x0,
            y0,
            block_w,
            block_h,
            luma_start_x,
            luma_start_y,
            luma_inside_x,
            luma_inside_y,
        )?;
    }

    let (y_dir, var) = if (pri_base == 0 && uv_pri == 0) || luma_flat {
        (0, 0)
    } else {
        if !(luma_pad_ready || luma_boundary_ready) {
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
        cdef_direction_padded_with(backend, pad, ctx.coeff_shift)
    };
    let [y_filter, uv_filter] = block_filters(ctx, y_dir, var);
    let y_zero = y_filter.pri_str == 0 && sec_str == 0;
    let uv_zero = uv_pri == 0 && uv_sec == 0;
    if !(y_zero || ctx.luma_lossless) {
        if luma_flat {
            if ctx.fill_flat[0] {
                fill_rect(filtered_y, x0, y0, block_w, block_h, pad[0])?;
            }
        } else if luma_pad_ready || luma_boundary_ready {
            filter_pad_into(
                backend,
                filtered_y,
                pad,
                x0,
                y0,
                block_w,
                block_h,
                &y_filter,
                luma_boundary_ready,
            )?;
        } else {
            compute_cdef_filter_plane::<S>(
                backend, luma_snap, ctx, false, &y_filter, pad, filtered_y,
            )?;
        }
    } else if y_zero && !ctx.luma_lossless && (pri_base != 0 || sec_str != 0) && ctx.fill_flat[0] {
        filtered_y
            .copy_columns_from(luma_snap, (y0, y0 + block_h), (x0, x0 + block_w))
            .ok_or(CdefError::Workspace)?;
    }
    if uv_zero || ctx.chroma_lossless {
        return Ok(());
    }
    match (u_snap, v_snap, filtered_u, filtered_v) {
        (None, None, _, _) => Ok(()),
        (Some(u_snap), Some(v_snap), Some(filtered_u), Some(filtered_v)) => {
            if compute_cdef_chroma_pair::<S>(
                backend, u_snap, v_snap, ctx, &uv_filter, pad, filtered_u, filtered_v,
            )? {
                return Ok(());
            }
            compute_cdef_filter_plane::<S>(
                backend, u_snap, ctx, true, &uv_filter, pad, filtered_u,
            )?;
            compute_cdef_filter_plane::<S>(backend, v_snap, ctx, true, &uv_filter, pad, filtered_v)
        }
        _ => Err(CdefError::Workspace),
    }
}

/// AV2 § 7.18.3 CDEF over one interior 4x4 chroma block of both planes at once.
///
/// The two chroma planes share the block's geometry and every filter parameter,
/// so one interleaved 16-lane pass replaces two 8-lane passes plus a second
/// geometry derivation and a second tap gather. Returns `false` when the block
/// is not the interior `4x4` case the interleaved scratch covers, which leaves
/// the caller on the per-plane path.
#[expect(clippy::too_many_arguments)]
fn compute_cdef_chroma_pair<S: ReconSample>(
    backend: SimdBackend,
    u_snap: FramePlane<'_, S>,
    v_snap: FramePlane<'_, S>,
    ctx: &CdefBlockCtx,
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    filtered_u: &mut StripePlane<S>,
    filtered_v: &mut StripePlane<S>,
) -> Result<bool, CdefError> {
    let x0 = (ctx.c * MI_SIZE) >> ctx.sub_x;
    let y0 = (ctx.r * MI_SIZE) >> ctx.sub_y;
    let (w, h) = ((8 >> ctx.sub_x), (8 >> ctx.sub_y));
    if (w, h) != (CHROMA_PAIR_SIDE, CHROMA_PAIR_SIDE) {
        return Ok(false);
    }
    let inside_x = ((ctx.mi_cols * MI_SIZE) >> ctx.sub_x).min(u_snap.width());
    let inside_y = ((ctx.mi_rows * MI_SIZE) >> ctx.sub_y).min(u_snap.frame_height());
    let start_x = (ctx.mi_col_start * MI_SIZE) >> ctx.sub_x;
    let start_y = (ctx.mi_row_start * MI_SIZE) >> ctx.sub_y;
    if !(x0 >= start_x + CDEF_TAP_REACH
        && y0 >= start_y + CDEF_TAP_REACH
        && x0 + w - 1 + CDEF_TAP_REACH < inside_x
        && y0 + h - 1 + CDEF_TAP_REACH < inside_y
        && y0 >= u_snap.origin_y() + CDEF_TAP_REACH
        && y0 + h + CDEF_TAP_REACH <= u_snap.end_y())
    {
        return Ok(false);
    }
    let span = w + 2 * CDEF_TAP_REACH;
    let left = x0 - CDEF_TAP_REACH;
    if left + span > u_snap.width() || u_snap.stride() != v_snap.stride() {
        return Ok(false);
    }
    let base = (y0 - u_snap.origin_y() - CDEF_TAP_REACH) * u_snap.stride() + left;
    let (u_samples, v_samples) = (u_snap.samples(), v_snap.samples());
    if let (Some(u), Some(v)) = (S::u16_slice(u_samples), S::u16_slice(v_samples)) {
        gather_chroma_pair(backend, u, v, base, u_snap.stride(), pad)?;
    } else if let (Some(u), Some(v)) = (S::u8_slice(u_samples), S::u8_slice(v_samples)) {
        gather_chroma_pair(backend, u, v, base, u_snap.stride(), pad)?;
    } else {
        return Ok(false);
    }
    write_chroma_pair(
        backend,
        pad,
        S::MAX_VALUE > u16::from(u8::MAX)
            && filter.coeff_shift > 0
            && window_flat::<CDEF_PAIR_STRIDE, 8, 16, 2, CDEF_PADDED_AREA>(backend, pad),
        [ctx.fill_flat[1], ctx.fill_flat[2]],
        |output| cdef_filter_block_chroma_pair_with(backend, pad, h, filter, output),
        (filtered_u, filtered_v),
        (x0, y0),
    )?;
    Ok(true)
}

/// Writes one interior chroma pair from its gathered interleaved taps in
/// `pad`: when both planes are `flat`, the flat values of the planes `fill`
/// marks, else the output of `filter_pair`.
#[expect(
    clippy::inline_always,
    reason = "measured: out of line it slowed 8-bit CDEF"
)]
#[inline(always)]
fn write_chroma_pair<T: ReconSample>(
    backend: SimdBackend,
    pad: &[u16],
    flat: bool,
    fill: [bool; 2],
    filter_pair: impl FnOnce(&mut [u16; CDEF_PAIR_OUTPUT]) -> bool,
    (filtered_u, filtered_v): (&mut StripePlane<T>, &mut StripePlane<T>),
    (x0, y0): (usize, usize),
) -> Result<(), CdefError> {
    if flat {
        let side = CHROMA_PAIR_SIDE;
        let [u, v] = *pad.first_chunk().ok_or(CdefError::Workspace)?;
        if fill[0] {
            fill_rect(filtered_u, x0, y0, side, side, u)?;
        }
        if fill[1] {
            fill_rect(filtered_v, x0, y0, side, side, v)?;
        }
        return Ok(());
    }
    let mut output = [0u16; CDEF_PAIR_OUTPUT];
    if !filter_pair(&mut output) {
        return Err(CdefError::Workspace);
    }
    let u_rows = stripe_rows_from(filtered_u, x0, y0).ok_or(CdefError::Workspace)?;
    let v_rows = stripe_rows_from(filtered_v, x0, y0).ok_or(CdefError::Workspace)?;
    cdef_publish_chroma_pair_with(backend, &output, [u_rows, v_rows])
        .then_some(())
        .ok_or(CdefError::Workspace)
}

/// `plane`'s samples from `(x, y)` on, and its row stride, provided rows
/// keep `CHROMA_PAIR_SIDE` samples from `x` on.
fn stripe_rows_from<T: ReconSample>(
    plane: &mut StripePlane<T>,
    x: usize,
    y: usize,
) -> Option<(&mut [T], usize)> {
    let stride = plane.stride();
    if x.checked_add(CHROMA_PAIR_SIDE)? > plane.width() {
        return None;
    }
    let start = y
        .checked_sub(plane.origin_y())?
        .checked_mul(stride)?
        .checked_add(x)?;
    Some((plane.samples_mut().get_mut(start..)?, stride))
}

/// Interleaves the chroma pair's tap rows, `CHROMA_PAIR_SPAN` samples of each
/// plane from `base` on, into `pad` at `CDEF_PAIR_STRIDE` lanes per row.
///
/// Kept out of line: inlined into the stripe loop, it reloaded its plane
/// bases, lengths and stride from the stack for every row.
#[inline(never)]
fn gather_chroma_pair<T: ReconSample>(
    backend: SimdBackend,
    u_samples: &[T],
    v_samples: &[T],
    base: usize,
    stride: usize,
    pad: &mut [u16; CDEF_PADDED_AREA],
) -> Result<(), CdefError> {
    let gathered = splot_core::with_simd!(backend, simd => {
        gather_chroma_pair_lanes(simd, (u_samples, v_samples), base, stride, pad)
    });
    gathered.ok_or(CdefError::Workspace)
}

/// [`gather_chroma_pair`] with one `u` and one `v` row zipped per vector:
/// `u8` rows byte-interleaved then widened, `u16` rows interleaved as they are.
#[expect(clippy::inline_always, reason = "one dispatch per pair block")]
#[inline(always)]
fn gather_chroma_pair_lanes<S: Simd, T: ReconSample>(
    simd: S,
    (u_samples, v_samples): (&[T], &[T]),
    mut base: usize,
    stride: usize,
    pad: &mut [u16; CDEF_PADDED_AREA],
) -> Option<()> {
    for row in 0..CHROMA_PAIR_SIDE + 2 * CDEF_TAP_REACH {
        let u_row = u_samples.get(base..)?.first_chunk::<CHROMA_PAIR_SPAN>()?;
        let v_row = v_samples.get(base..)?.first_chunk::<CHROMA_PAIR_SPAN>()?;
        let lanes = pad
            .get_mut(row * CDEF_PAIR_STRIDE..)?
            .first_chunk_mut::<{ 2 * CHROMA_PAIR_SPAN }>()?;
        if let (Some(u), Some(v)) = (T::u8_slice(u_row), T::u8_slice(v_row)) {
            let bytes = |row: &[u8]| {
                let word = row
                    .first_chunk::<8>()
                    .map_or(0, |row| u64::from_le_bytes(*row));
                u64x2::load_array(simd, [word, 0]).bitcast::<u8x16<S>>()
            };
            let (low, high) = simd.widen_u8x16(simd.zip_low_u8x16(bytes(u), bytes(v)));
            *lanes = simd.combine_u16x8(low, high).into();
        } else {
            let (u, v) = (T::u16_slice(u_row)?, T::u16_slice(v_row)?);
            let (u, v) = (u16x8::from_slice(simd, u), u16x8::from_slice(simd, v));
            *lanes = simd
                .combine_u16x8(simd.zip_low_u16x8(u, v), simd.zip_high_u16x8(u, v))
                .into();
        }
        base += stride;
    }
    Some(())
}

fn compute_cdef_filter_plane<S: ReconSample>(
    backend: SimdBackend,
    snap: FramePlane<'_, S>,
    ctx: &CdefBlockCtx,
    chroma: bool,
    filter: &CdefBlockFilter,
    pad: &mut [u16; CDEF_PADDED_AREA],
    filtered: &mut StripePlane<S>,
) -> Result<(), CdefError> {
    let (sub_x, sub_y) = if chroma {
        (ctx.sub_x, ctx.sub_y)
    } else {
        (0, 0)
    };
    let x0 = (ctx.c * MI_SIZE) >> sub_x;
    let y0 = (ctx.r * MI_SIZE) >> sub_y;
    let w = (8 >> sub_x).min(snap.width().saturating_sub(x0));
    let h = (8 >> sub_y).min(snap.frame_height().saturating_sub(y0));
    if w == 0 || h == 0 {
        return Ok(());
    }

    let inside_x = ((ctx.mi_cols * MI_SIZE) >> sub_x).min(snap.width());
    let inside_y = ((ctx.mi_rows * MI_SIZE) >> sub_y).min(snap.frame_height());
    let start_x = (ctx.mi_col_start * MI_SIZE) >> sub_x;
    let start_y = (ctx.mi_row_start * MI_SIZE) >> sub_y;
    let interior = x0 >= start_x + CDEF_TAP_REACH
        && y0 >= start_y + CDEF_TAP_REACH
        && x0 + w - 1 + CDEF_TAP_REACH < inside_x
        && y0 + h - 1 + CDEF_TAP_REACH < inside_y;

    if interior {
        gather_interior_pad(snap, pad, x0, y0, w, h)?;
        return filter_pad_into(backend, filtered, pad, x0, y0, w, h, filter, false);
    }

    gather_boundary_pad(
        snap, pad, x0, y0, w, h, start_x, start_y, inside_x, inside_y,
    )?;
    filter_pad_into(backend, filtered, pad, x0, y0, w, h, filter, true)
}

/// Gathers the `w`x`h` block plus a two-sample border from `snap` into `pad`, in the
/// `CDEF_PADDED_SIDE`-wide layout [`cdef_filter_block_interior_to`] indexes. The caller
/// guarantees the bordered region is inside the filter region (interior block), so the
/// gather covers exactly the samples the kernel reads and `pad` needs no re-zeroing.
fn gather_interior_pad<S: ReconSample>(
    snap: FramePlane<'_, S>,
    pad: &mut [u16; CDEF_PADDED_AREA],
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> Result<(), CdefError> {
    let inside = y0 >= snap.origin_y() + CDEF_TAP_REACH && y0 + h + CDEF_TAP_REACH <= snap.end_y();
    let window_y = inside.then(|| y0 - snap.origin_y());
    let (width, stride) = (snap.width(), snap.stride());
    let windowed = window_y.and_then(|y0| {
        let samples = snap.samples();
        match (S::u16_slice(samples), S::u8_slice(samples)) {
            (Some(samples), _) => gather_interior_window(samples, width, stride, pad, x0, y0, w, h),
            (_, Some(samples)) => gather_interior_window(samples, width, stride, pad, x0, y0, w, h),
            _ => None,
        }
    });
    if let Some(gathered) = windowed {
        return gathered;
    }
    for r in 0..h + 2 * CDEF_TAP_REACH {
        let src = snap
            .row(y0 - CDEF_TAP_REACH + r)
            .and_then(|row| row.get(x0 - CDEF_TAP_REACH..x0 + w + CDEF_TAP_REACH))
            .ok_or(CdefError::Workspace)?;
        let dst_start = r * CDEF_PADDED_SIDE;
        let dst = pad
            .get_mut(dst_start..dst_start + src.len())
            .ok_or(CdefError::Workspace)?;
        for (dst, src) in dst.iter_mut().zip(src) {
            *dst = src.to_u16();
        }
    }
    Ok(())
}

/// [`gather_interior_rows`] for the block sizes CDEF filters, or `None` for
/// any other size.
#[expect(clippy::too_many_arguments)]
fn gather_interior_window<T: ReconSample>(
    samples: &[T],
    width: usize,
    stride: usize,
    pad: &mut [u16; CDEF_PADDED_AREA],
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> Option<Result<(), CdefError>> {
    Some(match (w, h) {
        (8, 8) => gather_interior_rows::<12, 12, CDEF_PADDED_SIDE, CDEF_PADDED_AREA, _>(
            samples, width, stride, pad, x0, y0,
        ),
        (4, 4) => gather_interior_rows::<8, 8, CDEF_PADDED_SIDE, CDEF_PADDED_AREA, _>(
            samples, width, stride, pad, x0, y0,
        ),
        (4, 8) => gather_interior_rows::<8, 12, CDEF_PADDED_SIDE, CDEF_PADDED_AREA, _>(
            samples, width, stride, pad, x0, y0,
        ),
        _ => return None,
    })
}

/// [`gather_interior_pad`] for `u16` or `u8` plane storage, widening `SPAN`
/// samples per row of `ROWS` rows off one hoisted row base.
fn gather_interior_rows<
    const SPAN: usize,
    const ROWS: usize,
    const DST_STRIDE: usize,
    const AREA: usize,
    T: ReconSample,
>(
    samples: &[T],
    width: usize,
    stride: usize,
    pad: &mut [u16; AREA],
    x0: usize,
    y0: usize,
) -> Result<(), CdefError> {
    let left = x0.checked_sub(CDEF_TAP_REACH).ok_or(CdefError::Workspace)?;
    if left + SPAN > width {
        return Err(CdefError::Workspace);
    }
    let mut base = y0
        .checked_sub(CDEF_TAP_REACH)
        .and_then(|top| top.checked_mul(stride))
        .and_then(|row| row.checked_add(left))
        .ok_or(CdefError::Workspace)?;
    for r in 0..ROWS {
        let src = samples
            .get(base..)
            .and_then(<[T]>::first_chunk::<SPAN>)
            .ok_or(CdefError::Workspace)?;
        let dst = pad
            .get_mut(r * DST_STRIDE..)
            .and_then(<[u16]>::first_chunk_mut::<SPAN>)
            .ok_or(CdefError::Workspace)?;
        for (dst, &src) in dst.iter_mut().zip(src) {
            *dst = src.to_u16();
        }
        base += stride;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn gather_boundary_pad<S: ReconSample>(
    snap: FramePlane<'_, S>,
    pad: &mut [u16; CDEF_PADDED_AREA],
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    start_x: usize,
    start_y: usize,
    inside_x: usize,
    inside_y: usize,
) -> Result<(), CdefError> {
    pad[..CDEF_PADDED_SIDE * CDEF_PADDED_SIDE].fill(CDEF_UNAVAILABLE);
    let source_x_start = x0.saturating_sub(CDEF_TAP_REACH).max(start_x);
    let source_x_end = x0
        .saturating_add(w)
        .saturating_add(CDEF_TAP_REACH)
        .min(inside_x);
    let destination_x = (source_x_start as isize - x0 as isize + CDEF_TAP_REACH as isize) as usize;
    let source_y_start = y0.saturating_sub(CDEF_TAP_REACH).max(start_y);
    let source_y_end = y0
        .saturating_add(h)
        .saturating_add(CDEF_TAP_REACH)
        .min(inside_y);
    if source_y_start >= source_y_end {
        return Ok(());
    }
    let width = source_x_end
        .checked_sub(source_x_start)
        .ok_or(CdefError::Workspace)?;
    let first_pad_row = (source_y_start as isize - y0 as isize + CDEF_TAP_REACH as isize) as usize;
    let rows = source_y_end - source_y_start;
    let origin_y = snap.origin_y();
    let stride = snap.stride();
    if source_y_start >= origin_y
        && source_y_end <= snap.end_y()
        && source_x_end <= snap.width()
        && let Some(first_base) = (source_y_start - origin_y)
            .checked_mul(stride)
            .and_then(|off| off.checked_add(source_x_start))
        && let Some(last_end) = (rows - 1)
            .checked_mul(stride)
            .and_then(|off| first_base.checked_add(off))
            .and_then(|off| off.checked_add(width))
        && let Some(window) = snap.samples().get(first_base..last_end)
    {
        if let Some(bytes) = S::u8_slice(window) {
            for r in 0..rows {
                let src = &bytes[r * stride..r * stride + width];
                let start = (first_pad_row + r) * CDEF_PADDED_SIDE + destination_x;
                let dst = pad
                    .get_mut(start..start + width)
                    .ok_or(CdefError::Workspace)?;
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = u16::from(s);
                }
            }
            return Ok(());
        }
        if let Some(words) = S::u16_slice(window) {
            for r in 0..rows {
                let src = &words[r * stride..r * stride + width];
                let start = (first_pad_row + r) * CDEF_PADDED_SIDE + destination_x;
                let dst = pad
                    .get_mut(start..start + width)
                    .ok_or(CdefError::Workspace)?;
                dst.copy_from_slice(src);
            }
            return Ok(());
        }
    }
    for r in 0..rows {
        let source = snap
            .row(source_y_start + r)
            .and_then(|row| row.get(source_x_start..source_x_end))
            .ok_or(CdefError::Workspace)?;
        let start = (first_pad_row + r) * CDEF_PADDED_SIDE + destination_x;
        let destination = pad
            .get_mut(start..start + source.len())
            .ok_or(CdefError::Workspace)?;
        for (destination, source) in destination.iter_mut().zip(source) {
            *destination = source.to_u16();
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn filter_pad_into<T: ReconSample>(
    backend: SimdBackend,
    filtered: &mut StripePlane<T>,
    pad: &[u16; CDEF_PADDED_AREA],
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    filter: &CdefBlockFilter,
    has_unavailable: bool,
) -> Result<(), CdefError> {
    let rect = PlaneRect::new(x0, y0, w, h).map_err(|_| CdefError::Geometry)?;
    let (output, stride) = filtered.rect_mut(rect).ok_or(CdefError::Workspace)?;
    let filtered = if has_unavailable {
        cdef_filter_block_boundary_to_valid_stride_with(backend, pad, w, h, filter, output, stride)
    } else {
        cdef_filter_block_interior_to_valid_stride_with(backend, pad, w, h, filter, output, stride)
    };
    if filtered {
        Ok(())
    } else {
        Err(CdefError::Workspace)
    }
}

const CDEF_TAP_REACH: usize = 2;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CdefError {
    #[error("CDEF geometry computation went out of range")]
    Geometry,
    #[error("CDEF workspace sample access went out of bounds")]
    Workspace,
    #[error("CDEF stripe output storage could not be reserved")]
    Allocation(splot_recon::PlaneId),
}

impl From<crate::filters::source::StripeCopyError> for CdefError {
    fn from(error: crate::filters::source::StripeCopyError) -> Self {
        match error {
            crate::filters::source::StripeCopyError::Allocation(plane) => Self::Allocation(plane),
            crate::filters::source::StripeCopyError::Geometry => Self::Geometry,
        }
    }
}

#[cfg(test)]
#[path = "cdef_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cdef_direct_tests.rs"]
mod direct_tests;
