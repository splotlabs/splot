// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! In-place loop-restoration application over a rolling filter stripe.

use super::{MI_SIZE, OwnedFilterSetup, StripeFringes, WienerNsLrReconSink};
use crate::Result;
use crate::bitstream::tile_payload::{
    LrUnitRestorationType, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};
use crate::filters::cdef::{CdefSkipGrid, PlaneStrip, PlaneStripMut};
use crate::support::reusable_scratch::with_reusable_scratch;
use splot_core::headers::frame::{FrameHeaderCore, FrameRestorationType, LrPlaneParams};
use splot_recon::{
    CheckedRows, LoopRestorationPlaneBounds, LoopRestorationSource, LoopRestorationSourceBounds,
    PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PC_WIENER_FULL_CLASSES,
    PcWienerClassifyParams, PcWienerClassifyScratch, PcWienerFilter, PlaneId, ReconError,
    ReconSample, Result as ReconResult, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
    WIENER_NS_LUMA_COEFFS, WIENER_NS_LUMA_TAP_RADIUS, WienerNsChromaFilter,
    WienerNsChromaLumaWindow, WienerNsChromaScratch, WienerNsLumaFilter, WienerNsLumaScratch,
    pc_wiener_classify_grid_padded_classes_into_with, pc_wiener_filter_block_padded_with,
    pc_wiener_filter_set_index, pc_wiener_subclass_table, wiener_ns_chroma_luma_window_with,
    wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with,
    wiener_ns_filter_luma_block_padded_cells_into_with,
    wiener_ns_filter_luma_block_padded_into_with,
};

thread_local! {
    static PC_WIENER_CLASSIFY_SCRATCH: std::cell::RefCell<PcWienerClassifyScratch> =
        std::cell::RefCell::new(PcWienerClassifyScratch::default());
    static WIENER_NS_LUMA_SCRATCH: std::cell::RefCell<WienerNsLumaScratch> =
        std::cell::RefCell::new(WienerNsLumaScratch::default());
    static WIENER_NS_CHROMA_SCRATCH: std::cell::RefCell<WienerNsChromaScratch> =
        std::cell::RefCell::new(WienerNsChromaScratch::default());
    static LR_SOURCE_SCRATCH: std::cell::Cell<Option<Box<LrSourceScratch>>> =
        const { std::cell::Cell::new(None) };
}

const MAX_RETAINED_LR_SCRATCH_ELEMENTS: usize = 256 * 1024;
const MAX_LR_WINDOW_ROWS: usize = 64 + 2 * PC_WIENER_CLASSIFY_READ_RADIUS;
const _: () = assert!(MAX_LR_WINDOW_ROWS <= 128);

const OVERFLOW_WINDOW: ReconError = ReconError::ArithmeticOverflow {
    context: "LR source window geometry",
};

#[derive(Default)]
struct LrSourceScratch {
    primary: Vec<u16>,
    secondary: Vec<u16>,
    primary8: Vec<u8>,
    secondary8: Vec<u8>,
    cell_subclasses: Vec<u8>,
}

impl LrSourceScratch {
    fn is_bounded(&self) -> bool {
        [
            self.primary.capacity(),
            self.secondary.capacity(),
            self.primary8.capacity(),
            self.secondary8.capacity(),
            self.cell_subclasses.capacity(),
        ]
        .into_iter()
        .all(|capacity| capacity <= MAX_RETAINED_LR_SCRATCH_ELEMENTS)
    }
}

fn with_lr_source_scratch<R>(f: impl FnOnce(&mut LrSourceScratch) -> R) -> R {
    super::rolling::with_bounded_tls_scratch(&LR_SOURCE_SCRATCH, LrSourceScratch::is_bounded, f)
}

#[derive(Clone, Copy)]
enum LumaLrKind<'a> {
    PcWiener {
        filter_set_index: usize,
    },
    WienerNonsep {
        num_classes: usize,
        filter_set_index: usize,
        coeffs: &'a [[i16; WIENER_NS_LUMA_COEFFS]],
    },
}

/// Read-only view of one plane's post-CCSO stripe + deblocked fringes + tile-seam overlaps.
#[derive(Clone, Copy)]
pub(super) struct LrPlaneSources<'a, T: ReconSample> {
    pub(super) plane_id: PlaneId,
    pub(super) cdef: PlaneStrip<'a, T>,
    pub(super) external_deblocked: Option<PlaneStrip<'a, T>>,
    pub(super) fringes: &'a StripeFringes<T>,
    pub(super) overlap: [Option<PlaneStrip<'a, T>>; 2],
}

impl<'a, T: ReconSample> LrPlaneSources<'a, T> {
    #[inline]
    fn curr_row(self, y: usize) -> Option<&'a [T]> {
        self.external_deblocked
            .map_or_else(|| self.fringes.row(self.plane_id, y), |ext| ext.row(y))
    }

    #[inline]
    fn cdef_row(self, y: usize) -> Option<&'a [T]> {
        self.cdef
            .row(y)
            .or_else(|| self.overlap[0].and_then(|b| b.row(y)))
            .or_else(|| self.overlap[1].and_then(|b| b.row(y)))
    }
}

fn lr_err(error: ReconError, plane: Option<PlaneId>) -> crate::error::DecodeError {
    match error {
        ReconError::WorkspaceAllocationFailed {
            plane: err_plane,
            context,
        } => ReconError::WorkspaceAllocationFailed {
            plane: plane.unwrap_or(err_plane),
            context,
        }
        .into(),
        _ => super::lr_pipeline_state_error(),
    }
}

fn lr_window_error(error: ReconError) -> crate::error::DecodeError {
    lr_err(error, None)
}

type LrFrameCoeffs = splot_core::tile::InlineVec<
    [i16; WIENER_NS_LUMA_COEFFS],
    { splot_core::headers::frame::MAX_WIENER_NS_CLASSES },
>;

fn luma_lr_frame_coeffs(plane: &LrPlaneParams, num_classes: usize) -> Result<LrFrameCoeffs> {
    let err = super::lr_pipeline_state_error;
    let bank = plane
        .frame_filter_bank
        .as_ref()
        .filter(|b| num_classes > 0 && b.classes.len() == num_classes)
        .ok_or_else(err)?;
    let mut coeffs = LrFrameCoeffs::default();
    for class in &bank.classes {
        coeffs
            .push(class.coeffs.as_ref().try_into().map_err(|_| err())?)
            .ok_or_else(err)?;
    }
    Ok(coeffs)
}

fn lr_unit_coeffs<const N: usize>(
    filters: &[WienerNsLrUnitFilter],
    block: &WienerNsLrSourceBlock,
) -> Result<[i16; N]> {
    let err = super::lr_pipeline_state_error;
    filters
        .get(block.unit_filter_index.ok_or_else(err)?)
        .filter(|f| {
            (f.plane, f.unit_row, f.unit_col, f.coeff_count)
                == (block.plane, block.unit_row, block.unit_col, N)
        })
        .ok_or_else(err)?
        .coeffs[..N]
        .try_into()
        .map_err(|_| err())
}

fn chroma_lr_frame_coeffs(plane: &LrPlaneParams) -> Result<[i16; WIENER_NS_CHROMA_COEFFS]> {
    let err = super::lr_pipeline_state_error;
    match plane
        .frame_filter_bank
        .as_ref()
        .ok_or_else(err)?
        .classes
        .as_ref()
    {
        [class] => class.coeffs.as_ref().try_into().map_err(|_| err()),
        _ => Err(err()),
    }
}

/// Splits `blocks` across AV2 § 7.20.1 shifted restoration stripes and
/// superblock columns when `bru_modes` is `Some`, retaining only `BRU_ACTIVE`
/// spans and failing closed if any covered superblock has no published mode.
pub(crate) fn filter_lr_source_blocks_for_bru(
    blocks: Vec<WienerNsLrSourceBlock>,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
    subsampling: (usize, usize),
) -> Result<Vec<WienerNsLrSourceBlock>> {
    let Some(modes) = bru_modes else {
        return Ok(blocks);
    };
    let err = super::lr_pipeline_state_error;
    let mut filtered = Vec::with_capacity(blocks.len());
    for block in blocks.into_iter().filter(|b| b.plane < 3) {
        let (sub_x, sub_y) = if block.plane == 0 {
            (0, 0)
        } else {
            subsampling
        };
        let sb_w = (modes.sb_samples() >> sub_x).max(1);
        let (end_x, end_y) = (
            block.x.checked_add(block.width).ok_or_else(err)?,
            block.y.checked_add(block.height).ok_or_else(err)?,
        );
        let mut cur_y = block.y;
        while cur_y < end_y {
            let cur_mi = (cur_y << sub_y) / MI_SIZE;
            let next_y = ((((((cur_mi + 2) >> 4) + 1) * 16 - 2) * MI_SIZE) >> sub_y).min(end_y);
            if next_y <= cur_y {
                return Err(err());
            }
            let (mut cur_x, mut active_start) = (block.x, None);
            let mut push = |sx, ex| {
                filtered.push(WienerNsLrSourceBlock {
                    x: sx,
                    y: cur_y,
                    width: ex - sx,
                    height: next_y - cur_y,
                    ..block
                });
            };
            while cur_x < end_x {
                let next_x = ((cur_x / sb_w + 1) * sb_w).min(end_x);
                let active = modes
                    .lr_stripe_active(cur_mi, (cur_x << sub_x) / MI_SIZE, block.tile_mi_row_end)
                    .ok_or_else(err)?;
                if active {
                    active_start.get_or_insert(cur_x);
                } else if let Some(sx) = active_start.take() {
                    push(sx, cur_x);
                }
                cur_x = next_x;
            }
            if let Some(sx) = active_start {
                push(sx, end_x);
            }
            cur_y = next_y;
        }
    }
    Ok(filtered)
}

pub(crate) fn lr_source_blocks_by_plane(
    mut blocks: Vec<WienerNsLrSourceBlock>,
) -> (Vec<WienerNsLrSourceBlock>, [usize; 2]) {
    blocks.retain(|b| b.plane < 3);
    blocks.sort_unstable_by_key(|b| (b.plane, b.y, b.x));
    let y_end = blocks.partition_point(|b| b.plane < 1);
    let u_end = blocks.partition_point(|b| b.plane < 2);
    (blocks, [y_end, u_end])
}

pub fn clipped_lr_source_block(
    block: &WienerNsLrSourceBlock,
    plane_width: usize,
    plane_height: usize,
    luma_width: usize,
    luma_height: usize,
) -> Result<WienerNsLrSourceBlock> {
    let err = super::lr_pipeline_state_error;
    let mut c = *block;
    c.width = block
        .width
        .min(plane_width.checked_sub(block.x).ok_or_else(err)?);
    c.height = block
        .height
        .min(plane_height.checked_sub(block.y).ok_or_else(err)?);
    if c.width == 0 || c.height == 0 || luma_width == 0 || luma_height == 0 {
        return Err(err());
    }
    let (lex, ley) = (luma_width - 1, luma_height - 1);
    (c.luma_end_x, c.luma_end_y, c.luma_stripe_end_y) = (
        c.luma_end_x.min(lex),
        c.luma_end_y.min(ley),
        c.luma_stripe_end_y.min(ley),
    );
    if c.luma_start_x > c.luma_end_x
        || c.luma_start_y > c.luma_end_y
        || c.luma_stripe_start_y > c.luma_stripe_end_y
    {
        return Err(err());
    }
    Ok(c)
}

fn lr_block_in_rows(
    block: &WienerNsLrSourceBlock,
    start_y: usize,
    end_y: usize,
) -> Option<WienerNsLrSourceBlock> {
    let y = block.y.max(start_y);
    let end = block.y.checked_add(block.height)?.min(end_y);
    (y < end).then(|| WienerNsLrSourceBlock {
        y,
        height: end - y,
        ..*block
    })
}

pub(super) fn lr_blocks_near_rows(
    blocks: &[WienerNsLrSourceBlock],
    start_y: usize,
    end_y: usize,
) -> core::ops::Range<usize> {
    let end = blocks.partition_point(|b| b.y < end_y);
    let start = blocks[..end]
        .iter()
        .position(|b| lr_block_in_rows(b, start_y, end_y).is_some())
        .unwrap_or(end);
    start..end
}

fn same_chroma_lr_geometry(u: &WienerNsLrSourceBlock, v: &WienerNsLrSourceBlock) -> bool {
    let key = |b: &WienerNsLrSourceBlock| {
        [
            b.x,
            b.y,
            b.width,
            b.height,
            b.tile_mi_row_start,
            b.tile_mi_row_end,
            b.tile_mi_col_end,
            b.luma_start_x,
            b.luma_end_x,
            b.luma_start_y,
            b.luma_end_y,
            b.luma_stripe_start_y,
            b.luma_stripe_end_y,
        ]
    };
    key(u) == key(v)
}

fn lr_block_destination<'a, T: ReconSample>(
    dst: &'a mut PlaneStripMut<'_, T>,
    block: &WienerNsLrSourceBlock,
) -> Result<(&'a mut [T], usize)> {
    let err = super::lr_pipeline_state_error;
    let end_x = block.x.checked_add(block.width).ok_or_else(err)?;
    let end_y = block.y.checked_add(block.height).ok_or_else(err)?;
    if end_x > dst.width || block.y < dst.origin_y || end_y > dst.end_y() {
        return Err(err());
    }
    let start = (block.y - dst.origin_y)
        .checked_mul(dst.stride)
        .and_then(|off| off.checked_add(block.x))
        .ok_or_else(err)?;
    Ok((dst.samples.get_mut(start..).ok_or_else(err)?, dst.stride))
}

struct ChromaLrPlane<'a, 'b, T: ReconSample> {
    plane_id: PlaneId,
    frame_coeffs: Option<[i16; WIENER_NS_CHROMA_COEFFS]>,
    source: LrPlaneSources<'a, T>,
    post_lr: PlaneStripMut<'b, T>,
    blocks: &'a [WienerNsLrSourceBlock],
    start_y: usize,
    end_y: usize,
}

impl<'a, 'b, T: ReconSample> ChromaLrPlane<'a, 'b, T> {
    fn new(
        plane_id: PlaneId,
        active: bool,
        plane: Option<&LrPlaneParams>,
        blocks: &'a [WienerNsLrSourceBlock],
        source: Option<LrPlaneSources<'a, T>>,
        post_lr: Option<PlaneStripMut<'b, T>>,
    ) -> Result<Option<Self>> {
        let Some(plane) =
            plane.filter(|p| active && p.restoration_type == FrameRestorationType::WienerNonsep)
        else {
            return Ok(None);
        };
        let frame_coeffs = plane
            .frame_filters_on
            .then(|| chroma_lr_frame_coeffs(plane))
            .transpose()?;
        let source = source.ok_or_else(super::lr_pipeline_state_error)?;
        let post_lr = post_lr.ok_or_else(super::lr_pipeline_state_error)?;
        let (start_y, end_y) = (post_lr.origin_y, post_lr.end_y());
        Ok(Some(Self {
            plane_id,
            frame_coeffs,
            source,
            post_lr,
            blocks,
            start_y,
            end_y,
        }))
    }

    fn peek_block(&mut self) -> Option<WienerNsLrSourceBlock> {
        while let Some((first, rest)) = self.blocks.split_first() {
            if let Some(block) = lr_block_in_rows(first, self.start_y, self.end_y) {
                return Some(block);
            }
            self.blocks = rest;
        }
        None
    }

    fn take_if(
        block: Option<WienerNsLrSourceBlock>,
        slot: &mut Option<Self>,
    ) -> Result<Option<(WienerNsLrSourceBlock, &mut Self)>> {
        let (Some(block), Some(plane)) = (block, slot.as_mut()) else {
            return Ok(None);
        };
        plane.blocks = plane
            .blocks
            .split_first()
            .ok_or_else(super::lr_pipeline_state_error)?
            .1;
        if block.restoration_type != LrUnitRestorationType::WienerNonsep {
            return Err(super::lr_pipeline_state_error());
        }
        Ok(Some((block, plane)))
    }
}

struct LrWindowGeometry {
    resolved: LoopRestorationPlaneBounds,
    plane_height: usize,
    y0: isize,
    x0: isize,
    stride: usize,
    rows: usize,
    left: usize,
    right: usize,
    pre: usize,
    mid: usize,
    mid_start: usize,
}

impl LrWindowGeometry {
    fn new<T: ReconSample>(
        source: LrPlaneSources<'_, T>,
        bounds: &LoopRestorationSourceBounds,
        block_x: isize,
        block_y: isize,
        width: usize,
        height: usize,
        (radius_x, radius_y): (usize, usize),
    ) -> ReconResult<Self> {
        let (plane_width, plane_height) = (source.cdef.width, source.cdef.frame_height);
        let add2 = |n: usize, r: usize| n.checked_add(r.checked_mul(2)?);
        let (stride, rows) = (
            add2(width, radius_x).ok_or(OVERFLOW_WINDOW)?,
            add2(height, radius_y).ok_or(OVERFLOW_WINDOW)?,
        );
        let sub_r = |v: isize, r: usize| {
            isize::try_from(r)
                .ok()
                .and_then(|r| v.checked_sub(r))
                .ok_or(OVERFLOW_WINDOW)
        };
        let (x0, y0) = (sub_r(block_x, radius_x)?, sub_r(block_y, radius_y)?);
        let resolved = LoopRestorationPlaneBounds::new(source.plane_id, bounds)?;
        let (left, right) = (
            resolved.sample(isize::MIN, 0).x,
            resolved.sample(isize::MAX, 0).x,
        );
        if right >= plane_width {
            return Err(ReconError::InvalidBounds {
                context: "LR source frame bounds",
            });
        }
        let to_i = |v: usize| isize::try_from(v).map_err(|_| OVERFLOW_WINDOW);
        let (min_x, max_x, stride_i) = (to_i(left)?, to_i(right)?, to_i(stride)?);
        let pre = min_x
            .checked_sub(x0)
            .ok_or(OVERFLOW_WINDOW)?
            .clamp(0, stride_i) as usize;
        let post = x0
            .checked_add(stride_i)
            .and_then(|e| e.checked_sub(1)?.checked_sub(max_x))
            .ok_or(OVERFLOW_WINDOW)?
            .clamp(0, stride_i - pre as isize) as usize;
        Ok(Self {
            resolved,
            plane_height,
            y0,
            x0,
            stride,
            rows,
            left,
            right,
            pre,
            mid: stride - pre - post,
            mid_start: (x0 + pre as isize) as usize,
        })
    }

    fn row<'a, T: ReconSample>(
        &self,
        row_index: usize,
        source: LrPlaneSources<'a, T>,
    ) -> ReconResult<&'a [T]> {
        let y = isize::try_from(row_index)
            .ok()
            .and_then(|r| self.y0.checked_add(r))
            .ok_or(OVERFLOW_WINDOW)?;
        let sample = self.resolved.sample(0, y);
        if sample.y >= self.plane_height {
            return Err(ReconError::InvalidBounds {
                context: "LR source frame bounds",
            });
        }
        let (row, actual) = match sample.source {
            LoopRestorationSource::CurrFrame => (source.curr_row(sample.y), self.plane_height),
            LoopRestorationSource::CdefFrame => (source.cdef_row(sample.y), source.cdef.end_y()),
        };
        row.ok_or(ReconError::BufferLengthMismatch {
            expected: sample.y.saturating_add(1),
            actual,
        })
    }

    fn write<T: Copy>(&self, source_row: &[T], output: &mut [T]) -> ReconResult<()> {
        let len_err = |expected| ReconError::BufferLengthMismatch {
            expected,
            actual: source_row.len(),
        };
        let edge = |x: usize| source_row.get(x).copied().ok_or_else(|| len_err(x + 1));
        let (pre, mid) = (self.pre, self.mid);
        output[..pre].fill(edge(self.left)?);
        if mid > 0 {
            let end = self.mid_start.saturating_add(mid);
            output[pre..pre + mid].copy_from_slice(
                source_row
                    .get(self.mid_start..end)
                    .ok_or_else(|| len_err(end))?,
            );
        }
        output[pre + mid..].fill(edge(self.right)?);
        Ok(())
    }
}

struct LrSourceRows<'a, T> {
    rows: [&'a [T]; MAX_LR_WINDOW_ROWS],
    len: usize,
    radius: (usize, usize),
    origin_x: isize,
    origin_y: isize,
}

impl<'a, T: ReconSample> LrSourceRows<'a, T> {
    #[expect(clippy::too_many_arguments)]
    fn resolve(
        scratch: &'a mut Vec<T>,
        source: LrPlaneSources<'a, T>,
        bounds: &LoopRestorationSourceBounds,
        block_x: isize,
        block_y: isize,
        width: usize,
        height: usize,
        radius: (usize, usize),
    ) -> ReconResult<Self> {
        let geometry =
            LrWindowGeometry::new(source, bounds, block_x, block_y, width, height, radius)?;
        let (stride, len) = (geometry.stride, geometry.rows);
        if len > MAX_LR_WINDOW_ROWS {
            return Err(OVERFLOW_WINDOW);
        }
        reserve_window(
            scratch,
            source.plane_id,
            stride.checked_mul(len).ok_or(OVERFLOW_WINDOW)?,
        )?;
        let cdef_origin = isize::try_from(source.cdef.origin_y).map_err(|_| OVERFLOW_WINDOW)?;
        let (cdef_first, cdef_last) = geometry.resolved.cdef_rows();
        let cdef_first = cdef_first.max(cdef_origin);
        let cdef_start = |y: isize| {
            let row = usize::try_from(y.checked_sub(cdef_origin)?).ok()?;
            row.checked_mul(source.cdef.stride)?
                .checked_add(geometry.mid_start)
        };
        let unclipped = geometry.mid == stride;
        let mut rows: [&'a [T]; MAX_LR_WINDOW_ROWS] = [&[]; MAX_LR_WINDOW_ROWS];
        let mut in_scratch = 0u128;
        for (row_index, row) in rows.iter_mut().enumerate().take(len) {
            let y = geometry.y0 + row_index as isize;
            if unclipped
                && (cdef_first..=cdef_last).contains(&y)
                && let Some(samples) = cdef_start(y)
                    .and_then(|start| source.cdef.samples.get(start..start.checked_add(stride)?))
            {
                *row = samples;
                continue;
            }
            let src = geometry.row(row_index, source)?;
            if unclipped
                && let Some(samples) = src.get(geometry.mid_start..geometry.mid_start + stride)
            {
                *row = samples;
                continue;
            }
            geometry.write(
                src,
                &mut scratch[row_index * stride..(row_index + 1) * stride],
            )?;
            in_scratch |= 1 << row_index;
        }
        let scratch: &'a [T] = scratch;
        for (row_index, row) in rows.iter_mut().enumerate().take(len) {
            if in_scratch & (1 << row_index) != 0 {
                *row = &scratch[row_index * stride..(row_index + 1) * stride];
            }
        }
        Ok(Self {
            rows,
            len,
            radius,
            origin_x: geometry.x0,
            origin_y: geometry.y0,
        })
    }

    fn tail_offsets(&self, tap_radius: usize) -> Option<(usize, usize)> {
        Some((
            self.radius.1.checked_sub(tap_radius)?,
            self.radius.0.checked_sub(tap_radius)?,
        ))
    }
}

fn flat_lr_window<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    rows: &[&[T]],
    col: usize,
    width: usize,
) -> Option<u16> {
    let value = rows.first()?.get(col)?.to_u16();
    let end = col.checked_add(width)?;
    let start = col.min(end.saturating_sub(16));
    rows.iter()
        .all(|row| {
            row.get(start..end).is_some_and(|row| {
                splot_recon::cdef_row_holds_value_with(backend, row, value) == Some(true)
            })
        })
        .then_some(value)
}

fn for_each_lr_strip<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    rows: &[&[T]],
    col: usize,
    width: usize,
    radius: usize,
    max_sample: u16,
    mut run: impl FnMut(usize, usize, Option<u16>) -> Result<()>,
) -> Result<()> {
    const STRIP: usize = 64;
    let flat_at = |x: usize| {
        flat_lr_window(backend, rows, col + x, STRIP.min(width - x) + 2 * radius)
            .filter(|&value| value <= max_sample)
    };
    let (mut x, mut next) = (0, flat_at(0));
    while x < width {
        let flat = next.take();
        let mut end = (x + STRIP).min(width);
        while end < width {
            next = flat_at(end);
            if flat.is_some() || next.is_some() {
                break;
            }
            end = (end + STRIP).min(width);
        }
        run(x, end, flat)?;
        x = end;
    }
    Ok(())
}

fn reserve_window<T: ReconSample>(
    samples: &mut Vec<T>,
    plane: PlaneId,
    sample_count: usize,
) -> ReconResult<()> {
    if let Some(missing) = sample_count.checked_sub(samples.len()).filter(|n| *n > 0) {
        samples
            .try_reserve_exact(missing)
            .map_err(|_| ReconError::WorkspaceAllocationFailed {
                plane,
                context: "LR source window",
            })?;
        samples.resize(sample_count, T::default());
    }
    Ok(())
}

impl<T: ReconSample> WienerNsLrReconSink<T> {
    pub(crate) fn cdef_skip_grid(
        &mut self,
        core: &FrameHeaderCore,
        mi_rows: usize,
        mi_cols: usize,
    ) -> Result<Option<CdefSkipGrid>> {
        if core
            .cdef_params
            .as_ref()
            .is_none_or(|c| c.cdef_on_skip_txfm_frame_enable != Some(false))
        {
            return Ok(None);
        }
        let skip_grid = crate::filters::wienerns_lr::derive_cdef_skip_grid(
            mi_rows,
            mi_cols,
            &self.filter_records.tx_skip_records,
            core::mem::take(&mut self.filter_records.cdef_skip_grid_values),
        )
        .map_err(|_| super::lr_pipeline_state_error())?;
        Ok(Some(skip_grid))
    }
}

fn lr_writes_complete_rect(
    plane: PlaneId,
    frame_type: FrameRestorationType,
    block_type: LrUnitRestorationType,
) -> bool {
    match plane {
        PlaneId::Y => match frame_type {
            FrameRestorationType::WienerNonsep => block_type == LrUnitRestorationType::WienerNonsep,
            FrameRestorationType::PcWiener => block_type == LrUnitRestorationType::PcWiener,
            FrameRestorationType::Switchable => matches!(
                block_type,
                LrUnitRestorationType::PcWiener | LrUnitRestorationType::WienerNonsep
            ),
            FrameRestorationType::None => false,
        },
        PlaneId::U | PlaneId::V => {
            frame_type == FrameRestorationType::WienerNonsep
                && block_type == LrUnitRestorationType::WienerNonsep
        }
    }
}

/// Returns whether active LR blocks cover at least half of `[0..width] x [oy..ey]`.
pub(super) fn lr_dense_coverage(
    blocks: &[WienerNsLrSourceBlock],
    plane: PlaneId,
    frame_type: FrameRestorationType,
    (width, oy, ey): (usize, usize, usize),
) -> bool {
    if width == 0 || oy >= ey {
        return false;
    }
    let mut covered = 0usize;
    for b in blocks {
        if !lr_writes_complete_rect(plane, frame_type, b.restoration_type) {
            continue;
        }
        let by0 = b.y.max(oy);
        let by1 = b.y.saturating_add(b.height).min(ey);
        let bx1 = b.x.saturating_add(b.width).min(width);
        if by0 < by1 && b.x < bx1 {
            covered = covered.saturating_add((bx1 - b.x) * (by1 - by0));
        }
    }
    covered.saturating_mul(2) >= width * (ey - oy)
}

/// Copies from `post_ccso` into `dst` any rectangles of `dst.origin_y..dst.end_y()` not written
/// whole by an active restoration block in `blocks`.
pub(super) fn copy_lr_gaps<T: ReconSample>(
    blocks: &[WienerNsLrSourceBlock],
    plane: PlaneId,
    frame_type: FrameRestorationType,
    post_ccso: PlaneStrip<'_, T>,
    dst: &mut PlaneStripMut<'_, T>,
) -> Result<()> {
    let err = super::lr_pipeline_state_error;
    let (width, frame_height, start_y, end_y) =
        (dst.width, dst.frame_height, dst.origin_y, dst.end_y());
    if width == 0 || start_y >= end_y || end_y > frame_height {
        return Err(err());
    }
    let blocks = &blocks[lr_blocks_near_rows(blocks, start_y, end_y)];
    let span = |b: &WienerNsLrSourceBlock| {
        let ex = b.x.checked_add(b.width)?.min(width);
        let ey = b.y.checked_add(b.height)?.min(frame_height);
        Some(((b.x, ex), (b.y, ey)))
    };
    let mut copy_gap = |y0: usize, y1: usize, x0: usize, x1: usize| -> Result<()> {
        let (rows, span_w) = (y1.saturating_sub(y0), x1.saturating_sub(x0));
        if rows == 0 || span_w == 0 {
            return Ok(());
        }
        let s0 = (y0 - post_ccso.origin_y) * post_ccso.stride + x0;
        let d0 = (y0 - dst.origin_y) * dst.stride + x0;
        let s_need = (rows - 1) * post_ccso.stride + span_w;
        let d_need = (rows - 1) * dst.stride + span_w;
        let s_sl = post_ccso.samples.get(s0..s0 + s_need).ok_or_else(err)?;
        let d_sl = dst.samples.get_mut(d0..d0 + d_need).ok_or_else(err)?;
        for (dr, sr) in d_sl
            .chunks_mut(dst.stride)
            .zip(s_sl.chunks(post_ccso.stride))
        {
            dr[..span_w].copy_from_slice(&sr[..span_w]);
        }
        Ok(())
    };
    let mut y = start_y;
    while y < end_y {
        let mut next_y = end_y;
        for b in blocks {
            let (_, (top, bot)) = span(b).ok_or_else(err)?;
            if top > y {
                next_y = next_y.min(top);
            } else if bot > y {
                next_y = next_y.min(bot);
            }
        }
        let mut x = 0usize;
        for b in blocks {
            let ((left, right), (top, bot)) = span(b).ok_or_else(err)?;
            if top > y
                || bot <= y
                || !lr_writes_complete_rect(plane, frame_type, b.restoration_type)
            {
                continue;
            }
            if left > x {
                copy_gap(y, next_y, x, left)?;
            }
            x = x.max(right);
        }
        if x < width {
            copy_gap(y, next_y, x, width)?;
        }
        y = next_y;
    }
    Ok(())
}

impl<T: ReconSample> OwnedFilterSetup<T> {
    /// Filters active LR blocks directly in place into `dst` (which already holds post-CCSO
    /// samples when `!fill_flat_y`, so uncovered gaps and flat luma strips need zero writes).
    pub(super) fn apply_lr_stripe_in_place(
        &self,
        backend: splot_core::simd::SimdBackend,
        sources: &[Option<LrPlaneSources<'_, T>>; 3],
        mut dst: [Option<PlaneStripMut<'_, T>>; 3],
        plane_blocks: [&[WienerNsLrSourceBlock]; 3],
        active_planes: [bool; 3],
        fill_flat_y: bool,
    ) -> Result<()> {
        let Some(lr_params) = self.core.lr_params.as_ref() else {
            return Ok(());
        };
        let err = super::lr_pipeline_state_error;
        let luma_source = sources[0].ok_or_else(err)?;
        let [dst_y, dst_u, dst_v] = &mut dst;

        if let Some(plane) = lr_params.planes.first()
            && active_planes[0]
            && matches!(
                plane.restoration_type,
                FrameRestorationType::WienerNonsep
                    | FrameRestorationType::PcWiener
                    | FrameRestorationType::Switchable
            )
        {
            let qindex = self
                .core
                .quantization_params
                .as_ref()
                .ok_or(crate::error::DecodeHeaderStateError::InvalidSelectableTransformRecords)?
                .base_q_idx;
            let filter_set_index = pc_wiener_filter_set_index(qindex);
            let frame_coeffs = (plane.restoration_type != FrameRestorationType::PcWiener
                && plane.frame_filters_on)
                .then(|| {
                    let n = usize::from(plane.num_filter_classes.unwrap_or(1));
                    luma_lr_frame_coeffs(plane, n).map(|c| (c, n))
                })
                .transpose()?;
            let post_lr_y = dst_y.as_mut().ok_or_else(err)?;
            let (start_y, end_y) = (post_lr_y.origin_y, post_lr_y.end_y());
            for block in plane_blocks[0]
                .iter()
                .filter_map(|b| lr_block_in_rows(b, start_y, end_y))
            {
                let unit_coeffs;
                let kind = match block.restoration_type {
                    LrUnitRestorationType::PcWiener => LumaLrKind::PcWiener { filter_set_index },
                    LrUnitRestorationType::WienerNonsep => {
                        if let Some((coeffs, num_classes)) = frame_coeffs.as_ref() {
                            LumaLrKind::WienerNonsep {
                                num_classes: *num_classes,
                                filter_set_index,
                                coeffs,
                            }
                        } else {
                            unit_coeffs = [lr_unit_coeffs(&self.lr_unit_filters, &block)?];
                            LumaLrKind::WienerNonsep {
                                num_classes: 1,
                                filter_set_index: 0,
                                coeffs: &unit_coeffs,
                            }
                        }
                    }
                    LrUnitRestorationType::None => return Err(err()),
                };
                self.compute_luma_lr_block(
                    backend,
                    &block,
                    luma_source,
                    qindex,
                    kind,
                    post_lr_y,
                    fill_flat_y,
                )?;
            }
        }

        let mut u = ChromaLrPlane::new(
            PlaneId::U,
            active_planes[1],
            lr_params.planes.get(1),
            plane_blocks[1],
            sources[1],
            dst_u.take(),
        )?;
        let mut v = ChromaLrPlane::new(
            PlaneId::V,
            active_planes[2],
            lr_params.planes.get(2),
            plane_blocks[2],
            sources[2],
            dst_v.take(),
        )?;
        loop {
            let (ub, vb) = match (
                u.as_mut().and_then(ChromaLrPlane::peek_block),
                v.as_mut().and_then(ChromaLrPlane::peek_block),
            ) {
                (Some(ub), Some(vb)) if same_chroma_lr_geometry(&ub, &vb) => (Some(ub), Some(vb)),
                (Some(ub), Some(vb)) if (ub.y, ub.x) <= (vb.y, vb.x) => (Some(ub), None),
                (Some(_), Some(vb)) => (None, Some(vb)),
                (None, None) => break,
                pair => pair,
            };
            self.compute_chroma_lr_blocks(
                backend,
                [
                    ChromaLrPlane::take_if(ub, &mut u)?,
                    ChromaLrPlane::take_if(vb, &mut v)?,
                ],
                luma_source,
            )?;
        }
        Ok(())
    }

    fn compute_chroma_lr_blocks(
        &self,
        backend: splot_core::simd::SimdBackend,
        targets: [Option<(WienerNsLrSourceBlock, &mut ChromaLrPlane<'_, '_, T>)>; 2],
        luma_source: LrPlaneSources<'_, T>,
    ) -> Result<()> {
        let Some((first_block, first_plane)) = targets.iter().flatten().next() else {
            return Ok(());
        };
        let err = super::lr_pipeline_state_error;
        let (sub_x, sub_y) = self.plane_subsampling(first_plane.plane_id);
        let clipped = clipped_lr_source_block(
            first_block,
            self.luma_width.div_ceil(1 << sub_x),
            self.luma_height.div_ceil(1 << sub_y),
            self.luma_width,
            self.luma_height,
        )?;
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(
            &clipped,
            sub_x as u8,
            sub_y as u8,
        );
        let (block_x, block_y) = (
            isize::try_from(clipped.x).map_err(|_| err())?,
            isize::try_from(clipped.y).map_err(|_| err())?,
        );
        with_lr_source_scratch(|scratch| -> Result<()> {
            let LrSourceScratch {
                primary,
                secondary,
                primary8,
                secondary8,
                ..
            } = scratch;
            with_reusable_scratch(&WIENER_NS_CHROMA_SCRATCH, |chroma_scratch| -> Result<()> {
                let mut luma_scratch = Some(T::depth_vec(secondary8, secondary));
                let mut luma_ds_ready = false;
                for (block, plane) in targets.into_iter().flatten() {
                    let coeffs = match plane.frame_coeffs {
                        Some(coeffs) => coeffs,
                        None => lr_unit_coeffs(&self.lr_unit_filters, &block)?,
                    };
                    let (output, output_stride) =
                        lr_block_destination(&mut plane.post_lr, &clipped)?;
                    let params = WienerNsChromaFilter {
                        window: WienerNsChromaLumaWindow {
                            x: clipped.x,
                            y: clipped.y,
                            width: clipped.width,
                            height: clipped.height,
                            bit_depth: self.bit_depth,
                            subsampling_x: sub_x as u8,
                            subsampling_y: sub_y as u8,
                            luma_start_x: clipped.luma_start_x,
                            luma_end_x: clipped.luma_end_x,
                            mi_rows: self.mi_rows,
                            cfl_ds_filter_index: self.cfl_ds_filter_index,
                        },
                        output_stride,
                        coeffs: &coeffs,
                    };
                    let chroma_window = LrSourceRows::resolve(
                        T::depth_vec(primary8, primary),
                        plane.source,
                        &bounds,
                        block_x,
                        block_y,
                        clipped.width,
                        clipped.height,
                        (WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CHROMA_TAP_RADIUS),
                    )
                    .map_err(lr_window_error)?;
                    if params.reads_luma() && !luma_ds_ready {
                        let luma_window = LrSourceRows::resolve(
                            luma_scratch.take().ok_or_else(err)?,
                            luma_source,
                            &bounds,
                            block_x.checked_mul(1 << sub_x).ok_or_else(err)?,
                            block_y.checked_mul(1 << sub_y).ok_or_else(err)?,
                            clipped.width.checked_shl(sub_x as u32).ok_or_else(err)?,
                            clipped.height.checked_shl(sub_y as u32).ok_or_else(err)?,
                            (
                                WIENER_NS_CHROMA_TAP_RADIUS << sub_x,
                                WIENER_NS_CHROMA_TAP_RADIUS << sub_y,
                            ),
                        )
                        .map_err(lr_window_error)?;
                        let _ = wiener_ns_chroma_luma_window_with(
                            backend,
                            &params.window,
                            &luma_window.rows[..luma_window.len],
                            chroma_scratch,
                        )
                        .map_err(|e| lr_err(e, Some(plane.plane_id)))?;
                        luma_ds_ready = true;
                    }
                    wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                        backend,
                        output,
                        &params,
                        (&chroma_window.rows[..chroma_window.len], 0),
                        chroma_scratch,
                    )
                    .map_err(|e| lr_err(e, Some(plane.plane_id)))?;
                    self.preserve_lossless_lr_samples(
                        plane.plane_id,
                        &clipped,
                        plane.source,
                        output,
                        output_stride,
                    )?;
                }
                Ok(())
            })
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_luma_lr_block(
        &self,
        backend: splot_core::simd::SimdBackend,
        block: &WienerNsLrSourceBlock,
        source: LrPlaneSources<'_, T>,
        qindex: u32,
        kind: LumaLrKind<'_>,
        post_lr: &mut PlaneStripMut<'_, T>,
        fill_flat: bool,
    ) -> Result<()> {
        let err = super::lr_pipeline_state_error;
        let block = clipped_lr_source_block(
            block,
            self.luma_width,
            self.luma_height,
            self.luma_width,
            self.luma_height,
        )?;
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&block, 0, 0);
        let (block_x, block_y) = (
            isize::try_from(block.x).map_err(|_| err())?,
            isize::try_from(block.y).map_err(|_| err())?,
        );
        let (output, output_stride) = lr_block_destination(post_lr, &block)?;
        let tap_radius = match kind {
            LumaLrKind::PcWiener { .. } => PC_WIENER_FILTER_TAP_RADIUS,
            LumaLrKind::WienerNonsep { .. } => WIENER_NS_LUMA_TAP_RADIUS,
        };
        with_lr_source_scratch(|scratch| -> Result<()> {
            let LrSourceScratch {
                primary,
                primary8,
                cell_subclasses,
                ..
            } = scratch;
            let window = LrSourceRows::resolve(
                T::depth_vec(primary8, primary),
                source,
                &bounds,
                block_x,
                block_y,
                block.width,
                block.height,
                [tap_radius.max(PC_WIENER_CLASSIFY_READ_RADIUS); 2].into(),
            )
            .map_err(lr_window_error)?;
            let checked =
                CheckedRows::new_with(backend, &window.rows[..window.len], self.bit_depth)
                    .map_err(lr_window_error)?;
            let (skip_rows, col) = window.tail_offsets(tap_radius).ok_or_else(err)?;
            let tail = checked
                .sub_rows(skip_rows, window.len - skip_rows)
                .ok_or_else(err)?;
            for_each_lr_strip(
                backend,
                tail.rows(),
                col,
                block.width,
                tap_radius,
                self.bit_depth.max_sample(),
                |x, end, flat| {
                    if let Some(val) = flat {
                        if fill_flat {
                            let v = T::try_from_u16(val).map_err(|_| err())?;
                            let out = output.get_mut(x..).ok_or_else(err)?;
                            for row in out.chunks_mut(output_stride).take(block.height) {
                                row.get_mut(..end - x).ok_or_else(err)?.fill(v);
                            }
                        }
                        return Ok(());
                    }
                    let output = output.get_mut(x..).ok_or_else(err)?;
                    let sub = WienerNsLrSourceBlock {
                        x: block.x + x,
                        width: end - x,
                        ..block
                    };
                    let src = (tail, col + x);
                    let cls_args = match kind {
                        LumaLrKind::PcWiener { filter_set_index } => {
                            Some((PC_WIENER_FULL_CLASSES, filter_set_index))
                        }
                        LumaLrKind::WienerNonsep {
                            num_classes,
                            filter_set_index,
                            ..
                        } => (num_classes > 1).then_some((num_classes, filter_set_index)),
                    };
                    let cell_map = cls_args
                        .map(|(classes, fset)| {
                            self.luma_lr_cell_subclasses(
                                backend,
                                &sub,
                                (checked, window.origin_x, window.origin_y),
                                qindex,
                                classes,
                                fset,
                                cell_subclasses,
                            )
                        })
                        .transpose()?;
                    match kind {
                        LumaLrKind::PcWiener { filter_set_index } => {
                            let params = PcWienerFilter {
                                width: sub.width,
                                height: sub.height,
                                output_stride,
                                bit_depth: self.bit_depth,
                                filter_set_index,
                                subclasses: cell_map.unwrap_or(&[]),
                            };
                            pc_wiener_filter_block_padded_with(backend, output, &params, src)
                                .map_err(lr_window_error)
                        }
                        LumaLrKind::WienerNonsep { coeffs, .. } => {
                            let params = WienerNsLumaFilter {
                                width: sub.width,
                                height: sub.height,
                                output_stride,
                                bit_depth: self.bit_depth,
                                coeffs_by_class: coeffs,
                            };
                            with_reusable_scratch(&WIENER_NS_LUMA_SCRATCH, |s| match cell_map {
                                Some(cells) => wiener_ns_filter_luma_block_padded_cells_into_with(
                                    backend, output, &params, src, cells, s,
                                ),
                                None => wiener_ns_filter_luma_block_padded_into_with(
                                    backend, output, &params, src, s,
                                ),
                            })
                            .map_err(lr_window_error)
                        }
                    }
                },
            )
        })?;
        self.preserve_lossless_lr_samples(PlaneId::Y, &block, source, output, output_stride)
    }

    fn preserve_lossless_lr_samples(
        &self,
        plane_id: PlaneId,
        block: &WienerNsLrSourceBlock,
        source: LrPlaneSources<'_, T>,
        output: &mut [T],
        output_stride: usize,
    ) -> Result<()> {
        let Some(lossless_grid) = self.lossless_grid.as_ref() else {
            return Ok(());
        };
        let err = super::lr_pipeline_state_error;
        let (sub_x, sub_y) = self.plane_subsampling(plane_id);
        for row in 0..block.height {
            let y = block.y.checked_add(row).ok_or_else(err)?;
            let src = source
                .external_deblocked
                .unwrap_or(source.cdef)
                .row(y)
                .ok_or_else(err)?;
            let start = row.checked_mul(output_stride).ok_or_else(err)?;
            let filtered = output.get_mut(start..start + block.width).ok_or_else(err)?;
            let mut col = 0;
            while col < block.width {
                let x = block.x + col;
                let next = (((((x << sub_x) / MI_SIZE + 1) * MI_SIZE) >> sub_x) - block.x)
                    .clamp(col + 1, block.width);
                if lossless_grid.plane_sample_lossless(plane_id, x, y, sub_x, sub_y) {
                    filtered[col..next]
                        .copy_from_slice(src.get(x..x + next - col).ok_or_else(err)?);
                }
                col = next;
            }
        }
        Ok(())
    }

    fn plane_subsampling(&self, plane_id: PlaneId) -> (usize, usize) {
        if plane_id == PlaneId::Y {
            (0, 0)
        } else {
            self.subsampling
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn luma_lr_cell_subclasses<'a>(
        &self,
        backend: splot_core::simd::SimdBackend,
        block: &WienerNsLrSourceBlock,
        (window, origin_x, origin_y): (CheckedRows<'_, T>, isize, isize),
        qindex: u32,
        num_classes: usize,
        filter_set_index: usize,
        cell_subclasses: &'a mut Vec<u8>,
    ) -> Result<&'a [u8]> {
        let err = super::lr_pipeline_state_error;
        let (cell_cols, cell_rows) = (
            block.width.div_ceil(MI_SIZE).max(1),
            block.height.div_ceil(MI_SIZE).max(1),
        );
        let tx_skip_grid = self.tx_skip_grid.as_ref().ok_or_else(err)?;
        let tile_start_y = block
            .tile_mi_row_start
            .checked_mul(MI_SIZE)
            .ok_or_else(err)?;
        let tile_end_y = block
            .tile_mi_row_end
            .checked_mul(MI_SIZE)
            .and_then(|v| v.checked_sub(1))
            .ok_or_else(err)?;
        let subclass_table =
            pc_wiener_subclass_table(num_classes, filter_set_index).map_err(lr_window_error)?;
        let last_x = (cell_cols - 1)
            .checked_mul(MI_SIZE)
            .and_then(|s| block.x.checked_add(s))
            .ok_or_else(err)?;
        let tile_end_x = block
            .tile_mi_col_end
            .checked_mul(MI_SIZE)
            .and_then(|e| e.checked_sub(1))
            .ok_or_else(err)?;
        let params = PcWienerClassifyParams {
            x: isize::try_from(block.x).map_err(|_| err())?,
            y: isize::try_from(block.y).map_err(|_| err())?,
            bit_depth: self.bit_depth,
            base_q_idx: qindex,
            block_start_x: (block.x >> 6) << 6,
            block_end_x: tile_end_x.min(((last_x >> 6) << 6).checked_add(63).ok_or_else(err)?),
            luma_stripe_start_y: block.luma_stripe_start_y,
            luma_stripe_end_y: block.luma_stripe_end_y,
            tile_start_y,
            tile_end_y,
        };
        with_reusable_scratch(&PC_WIENER_CLASSIFY_SCRATCH, |scratch| {
            pc_wiener_classify_grid_padded_classes_into_with::<T, _>(
                backend,
                &params,
                cell_cols,
                cell_rows,
                (window, 0, origin_x, origin_y),
                |run| tx_skip_grid.run(run.row, run.col, run.len),
                subclass_table,
                scratch,
                cell_subclasses,
            )
            .map_err(lr_window_error)
        })
    }
}

#[cfg(test)]
#[path = "final_filters_tests.rs"]
mod tests;
