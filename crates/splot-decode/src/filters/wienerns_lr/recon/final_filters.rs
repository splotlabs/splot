// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Final loop-filter application for the reconstruction sink.

use super::{MI_SIZE, StripeChain, WienerNsLrReconSink};
use crate::Result;
use crate::bitstream::tile_payload::{
    LrUnitRestorationType, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};
use crate::filters::cdef::{CdefFrame, CdefSkipGrid};
use crate::filters::source::{FramePlane, StripeCopyError, StripeInitialization, StripePlane};
use crate::support::reusable_scratch::with_reusable_scratch;
use splot_core::headers::frame::{FrameHeaderCore, FrameRestorationType, LrPlaneParams};
use splot_recon::{
    LoopRestorationPlaneBounds, LoopRestorationSource, LoopRestorationSourceBounds,
    PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PC_WIENER_FULL_CLASSES,
    PcWienerClassifyPaddedSource, PcWienerClassifyParams, PcWienerClassifyScratch, PcWienerFilter,
    PcWienerPaddedSource, PlaneId, PlaneRect, ReconError, ReconSample, Result as ReconResult,
    WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_LUMA_COEFFS,
    WIENER_NS_LUMA_TAP_RADIUS, WienerNsChromaFilter, WienerNsChromaPaddedSource,
    WienerNsChromaScratch, WienerNsLumaFilter, WienerNsLumaPaddedSource, WienerNsLumaScratch,
    pc_wiener_classify_grid_padded_classes_into_with, pc_wiener_filter_block_padded_with,
    pc_wiener_filter_set_index, pc_wiener_subclass_table,
    wiener_ns_filter_chroma_block_padded_into_with,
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

const MAX_RETAINED_LR_SCRATCH_ELEMENTS: usize = 64 * 1024;

#[derive(Default)]
struct LrSourceScratch {
    primary: Vec<u16>,
    secondary: Vec<u16>,
    primary8: Vec<u8>,
    secondary8: Vec<u8>,
    cell_subclasses: Vec<u8>,
}

pub(crate) struct LrFrame<'a, T: ReconSample> {
    pub(crate) deblocked_y: FramePlane<'a, T>,
    pub(crate) deblocked_u: Option<FramePlane<'a, T>>,
    pub(crate) deblocked_v: Option<FramePlane<'a, T>>,
    pub(crate) cdef_y: StripePlane<T>,
    pub(crate) cdef_u: Option<StripePlane<T>>,
    pub(crate) cdef_v: Option<StripePlane<T>>,
    pub(crate) post_lr_y: Option<StripePlane<T>>,
    pub(crate) post_lr_u: Option<StripePlane<T>>,
    pub(crate) post_lr_v: Option<StripePlane<T>>,
    /// The luma post-LR plane already holds the CDEF output, so a flat LR
    /// strip needs no write.
    post_lr_y_holds_cdef: bool,
}

pub(crate) struct FilteredStripe<T: ReconSample> {
    pub(crate) y: StripePlane<T>,
    pub(crate) u: Option<StripePlane<T>>,
    pub(crate) v: Option<StripePlane<T>>,
}

pub(crate) struct LrStripeOutput<T: ReconSample> {
    pub(crate) active_planes: [bool; 3],
    pub(crate) initializations: [StripeInitialization; 3],
    pub(crate) target: crate::pipeline::frame_progress::DirectStripeTarget<T>,
}

impl<'a, T: ReconSample> LrFrame<'a, T> {
    /// An active plane CDEF already filtered in place in its target keeps that
    /// target as the LR output, and LR reads a copy of the CDEF rows instead.
    fn from_cdef(
        mut frame: CdefFrame<'a, T>,
        active_planes: [bool; 3],
        initializations: [StripeInitialization; 3],
        mut target: crate::pipeline::frame_progress::DirectStripeTarget<T>,
    ) -> core::result::Result<Self, StripeCopyError> {
        let planes = [
            Some(&frame.filtered_y),
            frame.filtered_u.as_ref(),
            frame.filtered_v.as_ref(),
        ];
        for plane_id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            if !active_planes[plane_id.index()] {
                continue;
            }
            let plane = planes[plane_id.index()].ok_or(StripeCopyError::Geometry)?;
            let Some(direct_target) = target.get(plane_id) else {
                if plane.is_direct() {
                    continue;
                }
                return Err(StripeCopyError::Geometry);
            };
            StripePlane::preflight_copy_from_into(
                plane.view()?,
                plane.origin_y(),
                plane.end_y().ok_or(StripeCopyError::Geometry)?,
                Some(direct_target),
                initializations[plane_id.index()],
            )?;
        }
        let post_lr_y_holds_cdef = target.get(PlaneId::Y).is_none()
            || initializations[PlaneId::Y.index()] == StripeInitialization::CopyAll;
        let mut prepare = |plane_id: PlaneId, plane: Option<&mut StripePlane<T>>| {
            if !active_planes[plane_id.index()] {
                return Ok(None);
            }
            let plane = plane.ok_or(StripeCopyError::Geometry)?;
            let result = match target.take(plane_id) {
                Some(target) => plane.copy_into(Some(target), initializations[plane_id.index()]),
                None => plane
                    .copy_into(None, StripeInitialization::CopyAll)
                    .map(|cdef| core::mem::replace(plane, cdef)),
            };
            result.map(Some).map_err(|error| error.for_plane(plane_id))
        };
        let post_lr_y = prepare(PlaneId::Y, Some(&mut frame.filtered_y))?;
        let post_lr_u = prepare(PlaneId::U, frame.filtered_u.as_mut())?;
        let post_lr_v = prepare(PlaneId::V, frame.filtered_v.as_mut())?;
        Ok(Self {
            deblocked_y: frame.deblocked_y,
            deblocked_u: frame.deblocked_u,
            deblocked_v: frame.deblocked_v,
            cdef_y: frame.filtered_y,
            cdef_u: frame.filtered_u,
            cdef_v: frame.filtered_v,
            post_lr_y,
            post_lr_u,
            post_lr_v,
            post_lr_y_holds_cdef,
        })
    }

    pub(crate) fn into_filtered(self) -> FilteredStripe<T> {
        FilteredStripe {
            y: self.post_lr_y.unwrap_or(self.cdef_y),
            u: self.post_lr_u.or(self.cdef_u),
            v: self.post_lr_v.or(self.cdef_v),
        }
    }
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

fn lr_window_error(error: ReconError) -> crate::error::DecodeError {
    match error {
        ReconError::WorkspaceAllocationFailed { .. } => error.into(),
        _ => super::lr_pipeline_state_error(),
    }
}

fn lr_plane_window_error(error: &ReconError, plane: PlaneId) -> crate::error::DecodeError {
    match error {
        ReconError::WorkspaceAllocationFailed { context, .. } => {
            ReconError::WorkspaceAllocationFailed { plane, context }.into()
        }
        _ => super::lr_pipeline_state_error(),
    }
}

fn with_lr_source_scratch<R>(f: impl FnOnce(&mut LrSourceScratch) -> R) -> R {
    LR_SOURCE_SCRATCH.with(|slot| {
        let mut scratch = slot.take().unwrap_or_default();
        let result = f(&mut scratch);
        if scratch.is_bounded() {
            slot.set(Some(scratch));
        }
        result
    })
}

/// The frame filter bank's coefficients, one entry per class.
///
/// The bank holds at most sixteen classes, so the whole set
/// travels inline rather than in a list the caller allocates per stripe.
type LrFrameCoeffs = splot_core::tile::InlineVec<
    [i16; WIENER_NS_LUMA_COEFFS],
    { splot_core::headers::frame::MAX_WIENER_NS_CLASSES },
>;

fn luma_lr_frame_coeffs(plane: &LrPlaneParams, num_classes: usize) -> Result<LrFrameCoeffs> {
    if num_classes == 0 {
        return Err(super::lr_pipeline_state_error());
    }
    let Some(bank) = plane.frame_filter_bank.as_ref() else {
        return Err(super::lr_pipeline_state_error());
    };
    if bank.classes.len() != num_classes {
        return Err(super::lr_pipeline_state_error());
    }
    let mut coeffs = LrFrameCoeffs::default();
    for class in &bank.classes {
        let coeff: [i16; WIENER_NS_LUMA_COEFFS] = class
            .coeffs
            .as_ref()
            .try_into()
            .map_err(|_| super::lr_pipeline_state_error())?;
        coeffs
            .push(coeff)
            .ok_or_else(super::lr_pipeline_state_error)?;
    }
    Ok(coeffs)
}

fn luma_lr_unit_coeffs(
    filters: &[WienerNsLrUnitFilter],
    block: &WienerNsLrSourceBlock,
) -> Result<[i16; WIENER_NS_LUMA_COEFFS]> {
    let filter = lr_unit_filter_for_block(filters, block)?;
    if filter.coeff_count != WIENER_NS_LUMA_COEFFS {
        return Err(super::lr_pipeline_state_error());
    }
    let mut coeffs = [0i16; WIENER_NS_LUMA_COEFFS];
    coeffs.copy_from_slice(&filter.coeffs[..WIENER_NS_LUMA_COEFFS]);
    Ok(coeffs)
}

fn chroma_lr_frame_coeffs(plane: &LrPlaneParams) -> Result<[i16; WIENER_NS_CHROMA_COEFFS]> {
    let Some(bank) = plane.frame_filter_bank.as_ref() else {
        return Err(super::lr_pipeline_state_error());
    };
    let [class] = bank.classes.as_ref() else {
        return Err(super::lr_pipeline_state_error());
    };
    class
        .coeffs
        .as_ref()
        .try_into()
        .map_err(|_| super::lr_pipeline_state_error())
}

fn chroma_lr_unit_coeffs(
    filters: &[WienerNsLrUnitFilter],
    block: &WienerNsLrSourceBlock,
) -> Result<[i16; WIENER_NS_CHROMA_COEFFS]> {
    let filter = lr_unit_filter_for_block(filters, block)?;
    if filter.coeff_count != WIENER_NS_CHROMA_COEFFS {
        return Err(super::lr_pipeline_state_error());
    }
    Ok(filter.coeffs)
}

fn lr_unit_filter_for_block<'a>(
    filters: &'a [WienerNsLrUnitFilter],
    block: &WienerNsLrSourceBlock,
) -> Result<&'a WienerNsLrUnitFilter> {
    let filter = block
        .unit_filter_index
        .and_then(|index| filters.get(index))
        .ok_or_else(super::lr_pipeline_state_error)?;
    if filter.plane != block.plane
        || filter.unit_row != block.unit_row
        || filter.unit_col != block.unit_col
    {
        return Err(super::lr_pipeline_state_error());
    }
    Ok(filter)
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
    let mut filtered = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.plane >= 3 {
            continue;
        }
        let (sub_x, sub_y) = if block.plane == 0 {
            (0, 0)
        } else {
            subsampling
        };
        let sb_w = (modes.sb_samples() >> sub_x).max(1);
        let block_end_x = block
            .x
            .checked_add(block.width)
            .ok_or_else(super::lr_pipeline_state_error)?;
        let block_end_y = block
            .y
            .checked_add(block.height)
            .ok_or_else(super::lr_pipeline_state_error)?;
        let mut cur_y = block.y;
        while cur_y < block_end_y {
            let cur_mi = (cur_y << sub_y) / MI_SIZE;
            let stripe_end_mi = (((cur_mi + 2) >> 4) + 1) * 16 - 2;
            let next_y = ((stripe_end_mi * MI_SIZE) >> sub_y).min(block_end_y);
            if next_y <= cur_y {
                return Err(super::lr_pipeline_state_error());
            }
            let mut cur_x = block.x;
            let mut active_start: Option<usize> = None;
            while cur_x < block_end_x {
                let next_x = ((cur_x / sb_w + 1) * sb_w).min(block_end_x);
                let mi_col = (cur_x << sub_x) / MI_SIZE;
                let active = modes
                    .lr_stripe_active(cur_mi, mi_col, block.tile_mi_row_end)
                    .ok_or_else(super::lr_pipeline_state_error)?;
                match (active, active_start) {
                    (true, None) => active_start = Some(cur_x),
                    (true, Some(_)) | (false, None) => {}
                    (false, Some(start_x)) => {
                        let mut sub = block;
                        sub.x = start_x;
                        sub.y = cur_y;
                        sub.width = cur_x - start_x;
                        sub.height = next_y - cur_y;
                        filtered.push(sub);
                        active_start = None;
                    }
                }
                cur_x = next_x;
            }
            if let Some(start_x) = active_start {
                let mut sub = block;
                sub.x = start_x;
                sub.y = cur_y;
                sub.width = block_end_x - start_x;
                sub.height = next_y - cur_y;
                filtered.push(sub);
            }
            cur_y = next_y;
        }
    }
    Ok(filtered)
}

/// Sorts LR source blocks by `(plane, y, x)` and returns the Y and U
/// partition ends. The parse already merges each unit's rows per stripe,
/// and blocks of other units, tiles or stripes never merge.
pub(crate) fn lr_source_blocks_by_plane(
    mut blocks: Vec<WienerNsLrSourceBlock>,
) -> (Vec<WienerNsLrSourceBlock>, [usize; 2]) {
    blocks.retain(|block| block.plane < 3);
    blocks.sort_unstable_by_key(|block| (block.plane, block.y, block.x));
    debug_assert!(blocks.windows(2).all(|pair| {
        (pair[0].plane, pair[0].y, pair[0].x) != (pair[1].plane, pair[1].y, pair[1].x)
    }));
    let y_end = blocks.partition_point(|block| block.plane < 1);
    let u_end = blocks.partition_point(|block| block.plane < 2);
    (blocks, [y_end, u_end])
}

fn clipped_lr_source_block(
    block: &WienerNsLrSourceBlock,
    plane_width: usize,
    plane_height: usize,
    luma_width: usize,
    luma_height: usize,
) -> Result<WienerNsLrSourceBlock> {
    let mut clipped = *block;
    let remaining_width = plane_width
        .checked_sub(block.x)
        .ok_or_else(super::lr_pipeline_state_error)?;
    let remaining_height = plane_height
        .checked_sub(block.y)
        .ok_or_else(super::lr_pipeline_state_error)?;
    clipped.width = block.width.min(remaining_width);
    clipped.height = block.height.min(remaining_height);
    if clipped.width == 0 || clipped.height == 0 || luma_width == 0 || luma_height == 0 {
        return Err(super::lr_pipeline_state_error());
    }

    let luma_end_x = luma_width - 1;
    let luma_end_y = luma_height - 1;
    clipped.luma_end_x = clipped.luma_end_x.min(luma_end_x);
    clipped.luma_end_y = clipped.luma_end_y.min(luma_end_y);
    clipped.luma_stripe_end_y = clipped.luma_stripe_end_y.min(luma_end_y);
    if clipped.luma_start_x > clipped.luma_end_x
        || clipped.luma_start_y > clipped.luma_end_y
        || clipped.luma_stripe_start_y > clipped.luma_stripe_end_y
    {
        return Err(super::lr_pipeline_state_error());
    }
    Ok(clipped)
}

fn same_chroma_lr_geometry(u: &WienerNsLrSourceBlock, v: &WienerNsLrSourceBlock) -> bool {
    u.x == v.x
        && u.y == v.y
        && u.width == v.width
        && u.height == v.height
        && u.tile_mi_row_start == v.tile_mi_row_start
        && u.tile_mi_row_end == v.tile_mi_row_end
        && u.tile_mi_col_end == v.tile_mi_col_end
        && u.luma_start_x == v.luma_start_x
        && u.luma_end_x == v.luma_end_x
        && u.luma_start_y == v.luma_start_y
        && u.luma_end_y == v.luma_end_y
        && u.luma_stripe_start_y == v.luma_stripe_start_y
        && u.luma_stripe_end_y == v.luma_stripe_end_y
}

fn lr_block_in_rows(
    block: &WienerNsLrSourceBlock,
    start_y: usize,
    end_y: usize,
) -> Option<WienerNsLrSourceBlock> {
    let block_end = block.y.checked_add(block.height)?;
    let y = block.y.max(start_y);
    let end = block_end.min(end_y);
    if y >= end {
        return None;
    }
    let mut clipped = *block;
    clipped.y = y;
    clipped.height = end - y;
    Some(clipped)
}

fn lr_restoration_writes_complete_rectangle(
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

pub(super) fn lr_blocks_near_rows(
    blocks: &[WienerNsLrSourceBlock],
    start_y: usize,
    end_y: usize,
) -> core::ops::Range<usize> {
    let relevant_end = blocks.partition_point(|block| block.y < end_y);
    let relevant_start = blocks[..relevant_end]
        .iter()
        .position(|block| lr_block_in_rows(block, start_y, end_y).is_some())
        .unwrap_or(relevant_end);
    relevant_start..relevant_end
}

/// Calls `gap(rows, columns)` for each rectangle of the plane rows
/// `start_y..end_y` that no block of `blocks` writes whole, or returns `None`
/// on bad geometry or when `gap` does. Blocks out of column order can add
/// gaps that a block does write, never drop one.
fn for_each_lr_gap(
    blocks: &[WienerNsLrSourceBlock],
    plane: PlaneId,
    frame_type: FrameRestorationType,
    width: usize,
    frame_height: usize,
    (start_y, end_y): (usize, usize),
    mut gap: impl FnMut((usize, usize), (usize, usize)) -> Option<()>,
) -> Option<()> {
    if width == 0 || start_y >= end_y || end_y > frame_height {
        return None;
    }
    let blocks = &blocks[lr_blocks_near_rows(blocks, start_y, end_y)];
    let span = |block: &WienerNsLrSourceBlock| {
        let end_x = block.x.checked_add(block.width)?.min(width);
        let end_y = block.y.checked_add(block.height)?.min(frame_height);
        Some(((block.x, end_x), (block.y, end_y)))
    };
    let mut y = start_y;
    while y < end_y {
        let mut next_y = end_y;
        for block in blocks {
            let (_, (top, bottom)) = span(block)?;
            if top > y {
                next_y = next_y.min(top);
            } else if bottom > y {
                next_y = next_y.min(bottom);
            }
        }
        let mut x = 0usize;
        for block in blocks {
            let ((left, right), (top, bottom)) = span(block)?;
            if top > y
                || bottom <= y
                || !lr_restoration_writes_complete_rectangle(
                    plane,
                    frame_type,
                    block.restoration_type,
                )
            {
                continue;
            }
            if left > x {
                gap((y, next_y), (x, left))?;
            }
            x = x.max(right);
        }
        if x < width {
            gap((y, next_y), (x, width))?;
        }
        y = next_y;
    }
    Some(())
}

/// Copies from `cdef` into `post_lr` the samples that no block of `blocks`
/// writes whole, so that they hold the CDEF output after loop restoration.
fn copy_lr_gaps<T: ReconSample>(
    blocks: &[WienerNsLrSourceBlock],
    plane: PlaneId,
    frame_type: FrameRestorationType,
    cdef: &StripePlane<T>,
    post_lr: &mut StripePlane<T>,
) -> Result<()> {
    let source = cdef.view().map_err(|_| super::lr_pipeline_state_error())?;
    let rows = (
        post_lr.origin_y(),
        post_lr.end_y().ok_or_else(super::lr_pipeline_state_error)?,
    );
    let (width, frame_height) = (post_lr.width(), post_lr.frame_height());
    for_each_lr_gap(
        blocks,
        plane,
        frame_type,
        width,
        frame_height,
        rows,
        |rows, columns| post_lr.copy_columns_from(source, rows, columns),
    )
    .ok_or_else(super::lr_pipeline_state_error)
}

pub(crate) fn lr_initializations<T: ReconSample>(
    active_planes: [bool; 3],
    target: &crate::pipeline::frame_progress::DirectStripeTarget<T>,
) -> [StripeInitialization; 3] {
    [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| {
        if active_planes[plane.index()] && target.get(plane).is_some() {
            StripeInitialization::Partial
        } else {
            StripeInitialization::CopyAll
        }
    })
}

fn lr_block_destination<'a, T: ReconSample>(
    plane: &'a mut StripePlane<T>,
    block: &WienerNsLrSourceBlock,
) -> Result<(&'a mut [T], usize)> {
    if block
        .x
        .checked_add(block.width)
        .is_none_or(|end_x| end_x > plane.width())
    {
        return Err(super::lr_pipeline_state_error());
    }
    let rect = PlaneRect::new(block.x, block.y, block.width, block.height)
        .map_err(|_| super::lr_pipeline_state_error())?;
    plane
        .rect_mut(rect)
        .ok_or_else(super::lr_pipeline_state_error)
}

/// Post-CCSO rows adjacent to a stripe band, split per plane.
///
/// § 7.20.2 sources every in-stripe sample from `CdefFrame`, and § 7.20.1
/// stripes restart per tile row, so a band abutting a tile-row boundary needs
/// deringed rows the band itself never covers.
#[derive(Default)]
pub(crate) struct CdefOverlap<T: ReconSample> {
    pub(crate) y: Vec<StripePlane<T>>,
    pub(crate) u: Vec<StripePlane<T>>,
    pub(crate) v: Vec<StripePlane<T>>,
}

impl<T: ReconSample> CdefOverlap<T> {
    fn plane(&self, plane_id: PlaneId) -> &[StripePlane<T>] {
        match plane_id {
            PlaneId::Y => &self.y,
            PlaneId::U => &self.u,
            PlaneId::V => &self.v,
        }
    }
}

/// The geometry every row of one padded § 7.20.2 source window shares.
///
/// The § 7.20.2 column clip does not depend on the row, so every row
/// replicates its left edge sample over the first `pre` columns, copies
/// `mid` samples from `mid_start`, and replicates its right edge sample over
/// the rest.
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
    #[expect(clippy::too_many_arguments)]
    fn new<T: ReconSample>(
        plane: PlaneId,
        curr_plane: FramePlane<'_, T>,
        cdef_plane: &StripePlane<T>,
        bounds: &LoopRestorationSourceBounds,
        block_x: isize,
        block_y: isize,
        width: usize,
        height: usize,
        (radius_x, radius_y): (usize, usize),
    ) -> ReconResult<Self> {
        let plane_width = curr_plane.width();
        let plane_height = curr_plane.frame_height();
        if cdef_plane.width() != plane_width || cdef_plane.frame_height() != plane_height {
            return Err(ReconError::PcWienerInvalidBounds {
                field: "LR source frame bounds",
            });
        }
        let stride = width
            .checked_add(radius_x.checked_mul(2).ok_or(OVERFLOW_WINDOW)?)
            .ok_or(OVERFLOW_WINDOW)?;
        let rows = height
            .checked_add(radius_y.checked_mul(2).ok_or(OVERFLOW_WINDOW)?)
            .ok_or(OVERFLOW_WINDOW)?;
        let offset = |value: isize, radius: usize| value.checked_sub(isize::try_from(radius).ok()?);
        let x0 = offset(block_x, radius_x).ok_or(OVERFLOW_WINDOW)?;
        let resolved = LoopRestorationPlaneBounds::new(plane, bounds)?;
        let left = resolved.sample(isize::MIN, 0).x;
        let right = resolved.sample(isize::MAX, 0).x;
        if right >= plane_width {
            return Err(ReconError::PcWienerInvalidBounds {
                field: "LR source frame bounds",
            });
        }
        let min_x = isize::try_from(left).map_err(|_| OVERFLOW_WINDOW)?;
        let max_x = isize::try_from(right).map_err(|_| OVERFLOW_WINDOW)?;
        let stride_i = isize::try_from(stride).map_err(|_| OVERFLOW_WINDOW)?;
        let pre = min_x
            .checked_sub(x0)
            .ok_or(OVERFLOW_WINDOW)?
            .clamp(0, stride_i) as usize;
        let post = x0
            .checked_add(stride_i)
            .and_then(|end| end.checked_sub(1))
            .and_then(|last| last.checked_sub(max_x))
            .ok_or(OVERFLOW_WINDOW)?
            .clamp(
                0,
                stride_i.checked_sub(pre as isize).ok_or(OVERFLOW_WINDOW)?,
            ) as usize;
        Ok(Self {
            resolved,
            plane_height,
            y0: offset(block_y, radius_y).ok_or(OVERFLOW_WINDOW)?,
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

    /// Resolves window row `row_index` to its § 7.20.2 source row.
    fn row<'a, T: ReconSample>(
        &self,
        row_index: usize,
        curr_plane: FramePlane<'a, T>,
        cdef_plane: &'a StripePlane<T>,
        cdef_overlap: &'a [StripePlane<T>],
    ) -> ReconResult<&'a [T]> {
        let y = isize::try_from(row_index)
            .ok()
            .and_then(|row| self.y0.checked_add(row))
            .ok_or(OVERFLOW_WINDOW)?;
        let sample = self.resolved.sample(0, y);
        if sample.y >= self.plane_height {
            return Err(ReconError::PcWienerInvalidBounds {
                field: "LR source frame bounds",
            });
        }
        match sample.source {
            LoopRestorationSource::CurrFrame => {
                curr_plane
                    .row(sample.y)
                    .ok_or_else(|| ReconError::BufferLengthMismatch {
                        expected: sample.y.saturating_add(1),
                        actual: curr_plane.frame_height(),
                    })
            }
            LoopRestorationSource::CdefFrame => cdef_plane
                .row(sample.y)
                .or_else(|| cdef_overlap.iter().find_map(|plane| plane.row(sample.y)))
                .ok_or_else(|| ReconError::BufferLengthMismatch {
                    expected: sample.y.saturating_add(1),
                    actual: cdef_plane.end_y().unwrap_or(cdef_plane.origin_y()),
                }),
        }
    }

    /// The source samples of `row` themselves when no window column is
    /// clipped.
    fn borrowed<'a, T>(&self, row: &'a [T]) -> Option<&'a [T]> {
        if self.mid != self.stride {
            return None;
        }
        row.get(self.mid_start..self.mid_start.checked_add(self.stride)?)
    }

    fn write<T: Copy>(&self, source_row: &[T], output: &mut [T]) -> ReconResult<()> {
        let edge = |x: usize| {
            source_row
                .get(x)
                .copied()
                .ok_or(ReconError::BufferLengthMismatch {
                    expected: x.saturating_add(1),
                    actual: source_row.len(),
                })
        };
        let (pre, mid) = (self.pre, self.mid);
        output[..pre].fill(edge(self.left)?);
        if mid > 0 {
            let mid_end = self.mid_start.saturating_add(mid);
            let source = source_row.get(self.mid_start..mid_end).ok_or(
                ReconError::BufferLengthMismatch {
                    expected: mid_end,
                    actual: source_row.len(),
                },
            )?;
            for (output, &value) in output[pre..pre + mid].iter_mut().zip(source) {
                *output = value;
            }
        }
        output[pre + mid..].fill(edge(self.right)?);
        Ok(())
    }
}

/// A § 7.20.1 stripe is 64 luma rows and no LR block spans two, so a luma
/// source window never holds more rows than this, and a `u128` row mask
/// covers it.
const MAX_LR_WINDOW_ROWS: usize = 64 + 2 * PC_WIENER_CLASSIFY_READ_RADIUS;
const _: () = assert!(MAX_LR_WINDOW_ROWS <= 128);

/// A padded § 7.20.2 source window as rows: an unclipped row borrows its
/// source plane row, and only a clipped row is resolved into the
/// scratch.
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
        plane: PlaneId,
        curr_plane: FramePlane<'a, T>,
        cdef_plane: &'a StripePlane<T>,
        cdef_overlap: &'a [StripePlane<T>],
        bounds: &LoopRestorationSourceBounds,
        block_x: isize,
        block_y: isize,
        width: usize,
        height: usize,
        radius: (usize, usize),
    ) -> ReconResult<Self> {
        let geometry = LrWindowGeometry::new(
            plane, curr_plane, cdef_plane, bounds, block_x, block_y, width, height, radius,
        )?;
        let (stride, len) = (geometry.stride, geometry.rows);
        if len > MAX_LR_WINDOW_ROWS {
            return Err(OVERFLOW_WINDOW);
        }
        reserve_window(
            scratch,
            plane,
            stride.checked_mul(len).ok_or(OVERFLOW_WINDOW)?,
        )?;
        let cdef_origin = usize_to_isize_recon(cdef_plane.origin_y(), "LR source window rows")?;
        let (cdef_first, cdef_last) = geometry.resolved.cdef_rows();
        let cdef_first = cdef_first.max(cdef_origin);
        let cdef_start = |y: isize| {
            let row = usize::try_from(y.checked_sub(cdef_origin)?).ok()?;
            row.checked_mul(cdef_plane.stride())?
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
                    .and_then(|start| cdef_plane.samples().get(start..start.checked_add(stride)?))
            {
                *row = samples;
                continue;
            }
            let source = geometry.row(row_index, curr_plane, cdef_plane, cdef_overlap)?;
            if let Some(samples) = geometry.borrowed(source) {
                *row = samples;
                continue;
            }
            geometry.write(
                source,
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

    /// The rows reaching `tap_radius` around the block, and the column in
    /// each row where they start.
    fn tail(&self, tap_radius: usize) -> Option<(&[&'a [T]], usize)> {
        let skip_x = self.radius.0.checked_sub(tap_radius)?;
        let skip_y = self.radius.1.checked_sub(tap_radius)?;
        Some((self.rows.get(skip_y..self.len - skip_y)?, skip_x))
    }
}

/// The one value that the `width` columns from `col` of every row hold. A
/// window narrower than one SIMD check is checked with the columns to its
/// left that fill one, so it is not flat when they differ.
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
                crate::filters::cdef::holds_value(backend, row, value) == Some(true)
            })
        })
        .then_some(value)
}

/// Walks the `width` output columns of a luma LR block in 64-column strips
/// and calls `run(x, end, flat)` once for each flat strip, with its value,
/// and once for each run of uneven strips, with `None`. A strip is flat when
/// its whole tap reach, `radius` columns and rows past it in `rows` from
/// column `col`, holds one value `v <= max_sample`: the § 7.20.3 tap
/// differences are then zero and the § 7.20.4 taps sum to zero, so both
/// filters return `v`, and no other process reads the strip's classes.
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

fn fill_lr_rect<O: Copy>(
    output: &mut [O],
    stride: usize,
    width: usize,
    height: usize,
    value: O,
) -> Result<()> {
    for row in 0..height {
        let start = row
            .checked_mul(stride)
            .ok_or_else(super::lr_pipeline_state_error)?;
        output
            .get_mut(start..start.saturating_add(width))
            .ok_or_else(super::lr_pipeline_state_error)?
            .fill(value);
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

const OVERFLOW_WINDOW: ReconError = ReconError::ArithmeticOverflow {
    context: "LR source window geometry",
};

fn usize_to_isize_recon(value: usize, context: &'static str) -> ReconResult<isize> {
    isize::try_from(value).map_err(|_| ReconError::ArithmeticOverflow { context })
}

fn mi_to_luma_start_recon(mi: usize, context: &'static str) -> ReconResult<usize> {
    mi.checked_mul(MI_SIZE)
        .ok_or(ReconError::ArithmeticOverflow { context })
}

fn mi_to_luma_end_recon(mi_end: usize, context: &'static str) -> ReconResult<usize> {
    mi_to_luma_start_recon(mi_end, context)?
        .checked_sub(1)
        .ok_or(ReconError::ArithmeticOverflow { context })
}

impl<T: ReconSample> WienerNsLrReconSink<T> {
    pub(crate) fn cdef_skip_grid(
        &mut self,
        core: &FrameHeaderCore,
        mi_rows: usize,
        mi_cols: usize,
    ) -> Result<Option<CdefSkipGrid>> {
        if !crate::filters::wienerns_lr::cdef_uses_tx_skip(core) {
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

impl StripeChain<'_> {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn apply_lr_stripe<'a, T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        core: &FrameHeaderCore,
        cdef: CdefFrame<'a, T>,
        cdef_overlap: &CdefOverlap<T>,
        plane_blocks: [&[WienerNsLrSourceBlock]; 3],
        lr_unit_filters: &[WienerNsLrUnitFilter],
        output: LrStripeOutput<T>,
    ) -> Result<LrFrame<'a, T>> {
        let mut frame = LrFrame::from_cdef(
            cdef,
            output.active_planes,
            output.initializations,
            output.target,
        )
        .map_err(|error| match error {
            StripeCopyError::Allocation(plane) => {
                crate::error::DecodeError::from(ReconError::WorkspaceAllocationFailed {
                    plane,
                    context: "post-LR stripe copy",
                })
            }
            StripeCopyError::Geometry => super::lr_pipeline_state_error(),
        })?;
        let planes = [
            (Some(&frame.cdef_y), frame.post_lr_y.as_mut()),
            (frame.cdef_u.as_ref(), frame.post_lr_u.as_mut()),
            (frame.cdef_v.as_ref(), frame.post_lr_v.as_mut()),
        ];
        for (index, planes) in planes.into_iter().enumerate() {
            if let (Some(cdef), Some(post_lr)) = planes
                && output.initializations[index] == StripeInitialization::Partial
            {
                let frame_type = core
                    .lr_params
                    .as_ref()
                    .and_then(|params| params.planes.get(index))
                    .map_or(FrameRestorationType::None, |params| params.restoration_type);
                let plane = [PlaneId::Y, PlaneId::U, PlaneId::V][index];
                copy_lr_gaps(plane_blocks[index], plane, frame_type, cdef, post_lr)?;
            }
        }
        let Some(lr_params) = core.lr_params.as_ref() else {
            return Ok(frame);
        };

        if let Some(plane) = lr_params.planes.first()
            && matches!(
                plane.restoration_type,
                FrameRestorationType::WienerNonsep
                    | FrameRestorationType::PcWiener
                    | FrameRestorationType::Switchable
            )
            && output.active_planes[PlaneId::Y.index()]
        {
            let qindex = core
                .quantization_params
                .as_ref()
                .ok_or_else(crate::filters::wienerns_lr::selectable_missing_quantization_error)?
                .base_q_idx;
            let filter_set_index = pc_wiener_filter_set_index(qindex);
            let frame_coeffs = if matches!(
                plane.restoration_type,
                FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
            ) && plane.frame_filters_on
            {
                let num_classes = usize::from(plane.num_filter_classes.unwrap_or(1));
                Some((luma_lr_frame_coeffs(plane, num_classes)?, num_classes))
            } else {
                None
            };
            let start_y = frame.cdef_y.origin_y();
            let end_y = frame
                .cdef_y
                .end_y()
                .ok_or_else(super::lr_pipeline_state_error)?;
            let fill_flat = !frame.post_lr_y_holds_cdef;
            let post_lr_y = frame
                .post_lr_y
                .as_mut()
                .ok_or_else(super::lr_pipeline_state_error)?;
            for block in plane_blocks[PlaneId::Y.index()]
                .iter()
                .filter_map(|block| lr_block_in_rows(block, start_y, end_y))
            {
                match block.restoration_type {
                    LrUnitRestorationType::PcWiener => {
                        self.compute_pc_wiener_block(
                            backend,
                            &block,
                            frame.deblocked_y,
                            &frame.cdef_y,
                            &cdef_overlap.y,
                            qindex,
                            filter_set_index,
                            post_lr_y,
                            fill_flat,
                        )?;
                    }
                    LrUnitRestorationType::WienerNonsep => {
                        if let Some((coeffs, num_classes)) = frame_coeffs.as_ref() {
                            self.compute_luma_lr_block(
                                backend,
                                &block,
                                frame.deblocked_y,
                                &frame.cdef_y,
                                &cdef_overlap.y,
                                qindex,
                                *num_classes,
                                filter_set_index,
                                coeffs,
                                post_lr_y,
                                fill_flat,
                            )?;
                        } else {
                            let coeffs = [luma_lr_unit_coeffs(lr_unit_filters, &block)?];
                            self.compute_luma_lr_block(
                                backend,
                                &block,
                                frame.deblocked_y,
                                &frame.cdef_y,
                                &cdef_overlap.y,
                                qindex,
                                1,
                                0,
                                &coeffs,
                                post_lr_y,
                                fill_flat,
                            )?;
                        }
                    }
                    LrUnitRestorationType::None => return Err(super::lr_pipeline_state_error()),
                }
            }
        }

        let chroma_plane_setup =
            |plane_id: PlaneId| -> Result<Option<Option<[i16; WIENER_NS_CHROMA_COEFFS]>>> {
                if !output.active_planes[plane_id.index()] {
                    return Ok(None);
                }
                let Some(plane) = lr_params.planes.get(plane_id.index()) else {
                    return Ok(None);
                };
                if plane.restoration_type != FrameRestorationType::WienerNonsep {
                    return Ok(None);
                }
                Ok(Some(if plane.frame_filters_on {
                    Some(chroma_lr_frame_coeffs(plane)?)
                } else {
                    None
                }))
            };
        let u_setup = chroma_plane_setup(PlaneId::U)?;
        let v_setup = chroma_plane_setup(PlaneId::V)?;
        if let (Some(u_frame_coeffs), Some(v_frame_coeffs)) = (u_setup, v_setup) {
            let (curr_u, cdef_u, post_lr_u) = (
                *frame
                    .deblocked_u
                    .as_ref()
                    .ok_or_else(super::lr_pipeline_state_error)?,
                frame
                    .cdef_u
                    .as_ref()
                    .ok_or_else(super::lr_pipeline_state_error)?,
                frame
                    .post_lr_u
                    .as_mut()
                    .ok_or_else(super::lr_pipeline_state_error)?,
            );
            let (curr_v, cdef_v, post_lr_v) = (
                *frame
                    .deblocked_v
                    .as_ref()
                    .ok_or_else(super::lr_pipeline_state_error)?,
                frame
                    .cdef_v
                    .as_ref()
                    .ok_or_else(super::lr_pipeline_state_error)?,
                frame
                    .post_lr_v
                    .as_mut()
                    .ok_or_else(super::lr_pipeline_state_error)?,
            );
            let u_start_y = post_lr_u.origin_y();
            let u_end_y = post_lr_u
                .end_y()
                .ok_or_else(super::lr_pipeline_state_error)?;
            let v_start_y = post_lr_v.origin_y();
            let v_end_y = post_lr_v
                .end_y()
                .ok_or_else(super::lr_pipeline_state_error)?;
            let mut u_blocks = plane_blocks[PlaneId::U.index()]
                .iter()
                .filter_map(|block| lr_block_in_rows(block, u_start_y, u_end_y))
                .peekable();
            let mut v_blocks = plane_blocks[PlaneId::V.index()]
                .iter()
                .filter_map(|block| lr_block_in_rows(block, v_start_y, v_end_y))
                .peekable();
            loop {
                match (u_blocks.peek().copied(), v_blocks.peek().copied()) {
                    (Some(u_block), Some(v_block))
                        if same_chroma_lr_geometry(&u_block, &v_block) =>
                    {
                        u_blocks.next();
                        v_blocks.next();
                        if u_block.restoration_type != LrUnitRestorationType::WienerNonsep
                            || v_block.restoration_type != LrUnitRestorationType::WienerNonsep
                        {
                            return Err(super::lr_pipeline_state_error());
                        }
                        self.compute_chroma_lr_pair(
                            backend,
                            (&u_block, &v_block),
                            lr_unit_filters,
                            (u_frame_coeffs.as_ref(), v_frame_coeffs.as_ref()),
                            (curr_u, cdef_u, &cdef_overlap.u, post_lr_u),
                            (curr_v, cdef_v, &cdef_overlap.v, post_lr_v),
                            (frame.deblocked_y, &frame.cdef_y, &cdef_overlap.y),
                        )?;
                    }
                    (Some(u_block), Some(v_block))
                        if (u_block.y, u_block.x) <= (v_block.y, v_block.x) =>
                    {
                        u_blocks.next();
                        if u_block.restoration_type != LrUnitRestorationType::WienerNonsep {
                            return Err(super::lr_pipeline_state_error());
                        }
                        self.compute_chroma_lr_block(
                            backend,
                            PlaneId::U,
                            &u_block,
                            lr_unit_filters,
                            u_frame_coeffs.as_ref(),
                            curr_u,
                            cdef_u,
                            &cdef_overlap.u,
                            frame.deblocked_y,
                            &frame.cdef_y,
                            &cdef_overlap.y,
                            post_lr_u,
                        )?;
                    }
                    (_, Some(v_block)) => {
                        v_blocks.next();
                        if v_block.restoration_type != LrUnitRestorationType::WienerNonsep {
                            return Err(super::lr_pipeline_state_error());
                        }
                        self.compute_chroma_lr_block(
                            backend,
                            PlaneId::V,
                            &v_block,
                            lr_unit_filters,
                            v_frame_coeffs.as_ref(),
                            curr_v,
                            cdef_v,
                            &cdef_overlap.v,
                            frame.deblocked_y,
                            &frame.cdef_y,
                            &cdef_overlap.y,
                            post_lr_v,
                        )?;
                    }
                    (Some(u_block), None) => {
                        u_blocks.next();
                        if u_block.restoration_type != LrUnitRestorationType::WienerNonsep {
                            return Err(super::lr_pipeline_state_error());
                        }
                        self.compute_chroma_lr_block(
                            backend,
                            PlaneId::U,
                            &u_block,
                            lr_unit_filters,
                            u_frame_coeffs.as_ref(),
                            curr_u,
                            cdef_u,
                            &cdef_overlap.u,
                            frame.deblocked_y,
                            &frame.cdef_y,
                            &cdef_overlap.y,
                            post_lr_u,
                        )?;
                    }
                    (None, None) => break,
                }
            }
        } else {
            for (plane_id, frame_coeffs) in [(PlaneId::U, u_setup), (PlaneId::V, v_setup)] {
                let Some(frame_coeffs) = frame_coeffs else {
                    continue;
                };
                let (curr, cdef, post_lr) = match plane_id {
                    PlaneId::U => (
                        frame.deblocked_u.as_ref(),
                        frame.cdef_u.as_ref(),
                        frame.post_lr_u.as_mut(),
                    ),
                    PlaneId::V => (
                        frame.deblocked_v.as_ref(),
                        frame.cdef_v.as_ref(),
                        frame.post_lr_v.as_mut(),
                    ),
                    PlaneId::Y => return Err(super::lr_pipeline_state_error()),
                };
                let curr = curr.ok_or_else(super::lr_pipeline_state_error)?;
                let cdef = cdef.ok_or_else(super::lr_pipeline_state_error)?;
                let post_lr = post_lr.ok_or_else(super::lr_pipeline_state_error)?;
                let start_y = post_lr.origin_y();
                let end_y = post_lr.end_y().ok_or_else(super::lr_pipeline_state_error)?;
                for block in plane_blocks[plane_id.index()]
                    .iter()
                    .filter_map(|block| lr_block_in_rows(block, start_y, end_y))
                {
                    if block.restoration_type != LrUnitRestorationType::WienerNonsep {
                        return Err(super::lr_pipeline_state_error());
                    }
                    self.compute_chroma_lr_block(
                        backend,
                        plane_id,
                        &block,
                        lr_unit_filters,
                        frame_coeffs.as_ref(),
                        *curr,
                        cdef,
                        cdef_overlap.plane(plane_id),
                        frame.deblocked_y,
                        &frame.cdef_y,
                        &cdef_overlap.y,
                        post_lr,
                    )?;
                }
            }
        }
        Ok(frame)
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_pc_wiener_block<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        block: &WienerNsLrSourceBlock,
        curr_luma: FramePlane<'_, T>,
        cdef_luma: &StripePlane<T>,
        cdef_luma_overlap: &[StripePlane<T>],
        qindex: u32,
        filter_set_index: usize,
        post_lr: &mut StripePlane<T>,
        fill_flat: bool,
    ) -> Result<()> {
        let block = clipped_lr_source_block(
            block,
            self.luma_width,
            self.luma_height,
            self.luma_width,
            self.luma_height,
        )?;
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&block, 0, 0);
        let block_x = usize_to_isize_recon(block.x, "PC-Wiener block x")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let block_y = usize_to_isize_recon(block.y, "PC-Wiener block y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let (output, output_stride) = lr_block_destination(post_lr, &block)?;
        with_lr_source_scratch(|scratch| {
            let LrSourceScratch {
                primary,
                primary8,
                cell_subclasses,
                ..
            } = scratch;
            let window = LrSourceRows::resolve(
                T::depth_vec(primary8, primary),
                PlaneId::Y,
                curr_luma,
                cdef_luma,
                cdef_luma_overlap,
                &bounds,
                block_x,
                block_y,
                block.width,
                block.height,
                [PC_WIENER_CLASSIFY_READ_RADIUS.max(PC_WIENER_FILTER_TAP_RADIUS); 2].into(),
            )
            .map_err(lr_window_error)?;
            let (rows, col) = window
                .tail(PC_WIENER_FILTER_TAP_RADIUS)
                .ok_or_else(super::lr_pipeline_state_error)?;
            for_each_lr_strip(
                backend,
                rows,
                col,
                block.width,
                PC_WIENER_FILTER_TAP_RADIUS,
                self.bit_depth.max_sample(),
                |x, end, flat| {
                    if flat.is_some() && !fill_flat {
                        return Ok(());
                    }
                    let output = output
                        .get_mut(x..)
                        .ok_or_else(super::lr_pipeline_state_error)?;
                    if let Some(value) = flat {
                        let value =
                            T::try_from_u16(value).map_err(|_| super::lr_pipeline_state_error())?;
                        return fill_lr_rect(output, output_stride, end - x, block.height, value);
                    }
                    let mut sub = block;
                    sub.x += x;
                    sub.width = end - x;
                    let subclass_map = self.luma_lr_cell_subclasses(
                        backend,
                        &sub,
                        &window,
                        qindex,
                        PC_WIENER_FULL_CLASSES,
                        filter_set_index,
                        cell_subclasses,
                    )?;
                    let params = PcWienerFilter {
                        width: sub.width,
                        height: block.height,
                        output_stride,
                        bit_depth: self.bit_depth,
                        filter_set_index,
                        subclass_block_size: MI_SIZE,
                        subclasses: subclass_map,
                    };
                    let padded_source =
                        PcWienerPaddedSource::from_rows(rows, col + x, sub.width, block.height)
                            .map_err(lr_window_error)?;
                    pc_wiener_filter_block_padded_with(backend, output, &params, &padded_source)
                        .map_err(lr_window_error)
                },
            )?;
            self.preserve_lossless_lr_samples(PlaneId::Y, &block, curr_luma, output, output_stride)
        })
    }

    fn plane_dimensions(&self, plane_id: PlaneId) -> (usize, usize) {
        let (sub_x, sub_y) = self.plane_subsampling(plane_id);
        (
            self.luma_width.div_ceil(1 << sub_x),
            self.luma_height.div_ceil(1 << sub_y),
        )
    }

    #[expect(clippy::too_many_arguments, clippy::type_complexity)]
    fn compute_chroma_lr_pair<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        (u_block, v_block): (&WienerNsLrSourceBlock, &WienerNsLrSourceBlock),
        lr_unit_filters: &[WienerNsLrUnitFilter],
        (u_frame_coeffs, v_frame_coeffs): (
            Option<&[i16; WIENER_NS_CHROMA_COEFFS]>,
            Option<&[i16; WIENER_NS_CHROMA_COEFFS]>,
        ),
        (curr_u, cdef_u, cdef_u_overlap, post_lr_u): (
            FramePlane<'_, T>,
            &StripePlane<T>,
            &[StripePlane<T>],
            &mut StripePlane<T>,
        ),
        (curr_v, cdef_v, cdef_v_overlap, post_lr_v): (
            FramePlane<'_, T>,
            &StripePlane<T>,
            &[StripePlane<T>],
            &mut StripePlane<T>,
        ),
        (curr_luma, cdef_luma, cdef_luma_overlap): (
            FramePlane<'_, T>,
            &StripePlane<T>,
            &[StripePlane<T>],
        ),
    ) -> Result<()> {
        let (plane_width, plane_height) = self.plane_dimensions(PlaneId::U);
        let (sub_x, sub_y) = self.plane_subsampling(PlaneId::U);
        let u_block = clipped_lr_source_block(
            u_block,
            plane_width,
            plane_height,
            self.luma_width,
            self.luma_height,
        )?;
        let v_block = clipped_lr_source_block(
            v_block,
            plane_width,
            plane_height,
            self.luma_width,
            self.luma_height,
        )?;
        let u_coeffs = match u_frame_coeffs {
            Some(coeffs) => *coeffs,
            None => chroma_lr_unit_coeffs(lr_unit_filters, &u_block)?,
        };
        let v_coeffs = match v_frame_coeffs {
            Some(coeffs) => *coeffs,
            None => chroma_lr_unit_coeffs(lr_unit_filters, &v_block)?,
        };
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(
            &u_block,
            sub_x as u8,
            sub_y as u8,
        );
        let block_x = usize_to_isize_recon(u_block.x, "chroma LR block x")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let block_y = usize_to_isize_recon(u_block.y, "chroma LR block y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let (u_output, u_output_stride) = lr_block_destination(post_lr_u, &u_block)?;
        let (v_output, v_output_stride) = lr_block_destination(post_lr_v, &v_block)?;
        let make_params = |output_stride, coeffs| WienerNsChromaFilter {
            x: u_block.x,
            y: u_block.y,
            width: u_block.width,
            height: u_block.height,
            output_stride,
            bit_depth: self.bit_depth,
            coeffs,
            subsampling_x: sub_x as u8,
            subsampling_y: sub_y as u8,
            luma_start_x: u_block.luma_start_x,
            luma_end_x: u_block.luma_end_x,
            mi_rows: self.luma_height.div_ceil(MI_SIZE),
            cfl_ds_filter_index: self.cfl_ds_filter_index,
        };
        let u_params = make_params(u_output_stride, &u_coeffs);
        let v_params = make_params(v_output_stride, &v_coeffs);
        let reads_luma = u_params.reads_luma() || v_params.reads_luma();
        with_lr_source_scratch(|scratch| -> Result<()> {
            let LrSourceScratch {
                primary,
                secondary,
                primary8,
                secondary8,
                ..
            } = scratch;
            let luma_window = if reads_luma {
                let luma_radius_x = WIENER_NS_CHROMA_TAP_RADIUS << sub_x;
                let luma_radius_y = WIENER_NS_CHROMA_TAP_RADIUS << sub_y;
                let luma_block_x = block_x
                    .checked_mul(1 << sub_x)
                    .ok_or_else(super::lr_pipeline_state_error)?;
                let luma_block_y = block_y
                    .checked_mul(1 << sub_y)
                    .ok_or_else(super::lr_pipeline_state_error)?;
                Some(
                    LrSourceRows::resolve(
                        T::depth_vec(secondary8, secondary),
                        PlaneId::Y,
                        curr_luma,
                        cdef_luma,
                        cdef_luma_overlap,
                        &bounds,
                        luma_block_x,
                        luma_block_y,
                        u_block
                            .width
                            .checked_shl(sub_x as u32)
                            .ok_or_else(super::lr_pipeline_state_error)?,
                        u_block
                            .height
                            .checked_shl(sub_y as u32)
                            .ok_or_else(super::lr_pipeline_state_error)?,
                        (luma_radius_x, luma_radius_y),
                    )
                    .map_err(lr_window_error)?,
                )
            } else {
                None
            };
            let luma_rows = luma_window
                .as_ref()
                .map(|window| &window.rows[..window.len]);
            for (plane_id, curr_chroma, cdef_chroma, cdef_chroma_overlap, params, output) in [
                (
                    PlaneId::U,
                    curr_u,
                    cdef_u,
                    cdef_u_overlap,
                    &u_params,
                    &mut *u_output,
                ),
                (
                    PlaneId::V,
                    curr_v,
                    cdef_v,
                    cdef_v_overlap,
                    &v_params,
                    &mut *v_output,
                ),
            ] {
                let chroma_window = LrSourceRows::resolve(
                    T::depth_vec(primary8, primary),
                    plane_id,
                    curr_chroma,
                    cdef_chroma,
                    cdef_chroma_overlap,
                    &bounds,
                    block_x,
                    block_y,
                    u_block.width,
                    u_block.height,
                    (WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CHROMA_TAP_RADIUS),
                )
                .map_err(lr_window_error)?;
                let chroma_rows = &chroma_window.rows[..chroma_window.len];
                let padded_source = if params.reads_luma() {
                    let luma_rows = luma_rows.ok_or_else(super::lr_pipeline_state_error)?;
                    WienerNsChromaPaddedSource::from_rows(
                        (chroma_rows, 0),
                        (luma_rows, 0),
                        u_block.width,
                        u_block.height,
                        (sub_x as u8, sub_y as u8),
                    )
                } else {
                    WienerNsChromaPaddedSource::chroma_from_rows(
                        chroma_rows,
                        0,
                        u_block.width,
                        u_block.height,
                    )
                }
                .map_err(|error| lr_plane_window_error(&error, plane_id))?;
                with_reusable_scratch(&WIENER_NS_CHROMA_SCRATCH, |scratch| {
                    wiener_ns_filter_chroma_block_padded_into_with(
                        backend,
                        output,
                        params,
                        &padded_source,
                        scratch,
                    )
                })
                .map_err(|error| lr_plane_window_error(&error, plane_id))?;
            }
            Ok(())
        })?;
        self.preserve_lossless_lr_samples(PlaneId::U, &u_block, curr_u, u_output, u_output_stride)?;
        self.preserve_lossless_lr_samples(PlaneId::V, &v_block, curr_v, v_output, v_output_stride)
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_chroma_lr_block<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        plane_id: PlaneId,
        block: &WienerNsLrSourceBlock,
        lr_unit_filters: &[WienerNsLrUnitFilter],
        frame_coeffs: Option<&[i16; WIENER_NS_CHROMA_COEFFS]>,
        curr_chroma: FramePlane<'_, T>,
        cdef_chroma: &StripePlane<T>,
        cdef_chroma_overlap: &[StripePlane<T>],
        curr_luma: FramePlane<'_, T>,
        cdef_luma: &StripePlane<T>,
        cdef_luma_overlap: &[StripePlane<T>],
        post_lr: &mut StripePlane<T>,
    ) -> Result<()> {
        let (plane_width, plane_height) = self.plane_dimensions(plane_id);
        let (sub_x, sub_y) = self.plane_subsampling(plane_id);
        let block = clipped_lr_source_block(
            block,
            plane_width,
            plane_height,
            self.luma_width,
            self.luma_height,
        )?;
        let coeffs = match frame_coeffs {
            Some(coeffs) => *coeffs,
            None => chroma_lr_unit_coeffs(lr_unit_filters, &block)?,
        };
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(
            &block,
            sub_x as u8,
            sub_y as u8,
        );
        let block_x = usize_to_isize_recon(block.x, "chroma LR block x")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let block_y = usize_to_isize_recon(block.y, "chroma LR block y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let (output, output_stride) = lr_block_destination(post_lr, &block)?;
        {
            let params = WienerNsChromaFilter {
                x: block.x,
                y: block.y,
                width: block.width,
                height: block.height,
                output_stride,
                bit_depth: self.bit_depth,
                coeffs: &coeffs,
                subsampling_x: sub_x as u8,
                subsampling_y: sub_y as u8,
                luma_start_x: block.luma_start_x,
                luma_end_x: block.luma_end_x,
                mi_rows: self.luma_height.div_ceil(MI_SIZE),
                cfl_ds_filter_index: self.cfl_ds_filter_index,
            };
            with_lr_source_scratch(|scratch| -> Result<()> {
                let LrSourceScratch {
                    primary,
                    secondary,
                    primary8,
                    secondary8,
                    ..
                } = scratch;
                let chroma_window = LrSourceRows::resolve(
                    T::depth_vec(primary8, primary),
                    plane_id,
                    curr_chroma,
                    cdef_chroma,
                    cdef_chroma_overlap,
                    &bounds,
                    block_x,
                    block_y,
                    block.width,
                    block.height,
                    (WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CHROMA_TAP_RADIUS),
                )
                .map_err(lr_window_error)?;
                let chroma_rows = &chroma_window.rows[..chroma_window.len];
                let luma_window;
                let padded_source = if params.reads_luma() {
                    let luma_radius_x = WIENER_NS_CHROMA_TAP_RADIUS << sub_x;
                    let luma_radius_y = WIENER_NS_CHROMA_TAP_RADIUS << sub_y;
                    let luma_block_x = block_x
                        .checked_mul(1 << sub_x)
                        .ok_or_else(super::lr_pipeline_state_error)?;
                    let luma_block_y = block_y
                        .checked_mul(1 << sub_y)
                        .ok_or_else(super::lr_pipeline_state_error)?;
                    luma_window = LrSourceRows::resolve(
                        T::depth_vec(secondary8, secondary),
                        PlaneId::Y,
                        curr_luma,
                        cdef_luma,
                        cdef_luma_overlap,
                        &bounds,
                        luma_block_x,
                        luma_block_y,
                        block
                            .width
                            .checked_shl(sub_x as u32)
                            .ok_or_else(super::lr_pipeline_state_error)?,
                        block
                            .height
                            .checked_shl(sub_y as u32)
                            .ok_or_else(super::lr_pipeline_state_error)?,
                        (luma_radius_x, luma_radius_y),
                    )
                    .map_err(lr_window_error)?;
                    WienerNsChromaPaddedSource::from_rows(
                        (chroma_rows, 0),
                        (&luma_window.rows[..luma_window.len], 0),
                        block.width,
                        block.height,
                        (sub_x as u8, sub_y as u8),
                    )
                } else {
                    WienerNsChromaPaddedSource::chroma_from_rows(
                        chroma_rows,
                        0,
                        block.width,
                        block.height,
                    )
                }
                .map_err(|error| lr_plane_window_error(&error, plane_id))?;
                with_reusable_scratch(&WIENER_NS_CHROMA_SCRATCH, |scratch| {
                    wiener_ns_filter_chroma_block_padded_into_with(
                        backend,
                        output,
                        &params,
                        &padded_source,
                        scratch,
                    )
                })
                .map_err(|error| lr_plane_window_error(&error, plane_id))
            })?;
            self.preserve_lossless_lr_samples(plane_id, &block, curr_chroma, output, output_stride)
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_luma_lr_block<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        block: &WienerNsLrSourceBlock,
        curr_luma: FramePlane<'_, T>,
        cdef_luma: &StripePlane<T>,
        cdef_luma_overlap: &[StripePlane<T>],
        qindex: u32,
        num_classes: usize,
        filter_set_index: usize,
        coeffs: &[[i16; WIENER_NS_LUMA_COEFFS]],
        post_lr: &mut StripePlane<T>,
        fill_flat: bool,
    ) -> Result<()> {
        let block = clipped_lr_source_block(
            block,
            self.luma_width,
            self.luma_height,
            self.luma_width,
            self.luma_height,
        )?;
        let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&block, 0, 0);
        let block_x = usize_to_isize_recon(block.x, "luma LR block x")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let block_y = usize_to_isize_recon(block.y, "luma LR block y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let (output, output_stride) = lr_block_destination(post_lr, &block)?;
        with_lr_source_scratch(|scratch| -> Result<()> {
            let LrSourceScratch {
                primary,
                primary8,
                cell_subclasses,
                ..
            } = scratch;
            let window = LrSourceRows::resolve(
                T::depth_vec(primary8, primary),
                PlaneId::Y,
                curr_luma,
                cdef_luma,
                cdef_luma_overlap,
                &bounds,
                block_x,
                block_y,
                block.width,
                block.height,
                [WIENER_NS_LUMA_TAP_RADIUS.max(PC_WIENER_CLASSIFY_READ_RADIUS); 2].into(),
            )
            .map_err(lr_window_error)?;
            let (rows, col) = window
                .tail(WIENER_NS_LUMA_TAP_RADIUS)
                .ok_or_else(super::lr_pipeline_state_error)?;
            for_each_lr_strip(
                backend,
                rows,
                col,
                block.width,
                WIENER_NS_LUMA_TAP_RADIUS,
                self.bit_depth.max_sample(),
                |x, end, flat| {
                    if flat.is_some() && !fill_flat {
                        return Ok(());
                    }
                    let output = output
                        .get_mut(x..)
                        .ok_or_else(super::lr_pipeline_state_error)?;
                    let mut sub = block;
                    sub.x += x;
                    sub.width = end - x;
                    if let Some(value) = flat {
                        let value =
                            T::try_from_u16(value).map_err(|_| super::lr_pipeline_state_error())?;
                        return fill_lr_rect(output, output_stride, sub.width, sub.height, value);
                    }
                    let cell_subclass_map = if num_classes > 1 {
                        Some(self.luma_lr_cell_subclasses(
                            backend,
                            &sub,
                            &window,
                            qindex,
                            num_classes,
                            filter_set_index,
                            cell_subclasses,
                        )?)
                    } else {
                        None
                    };
                    let params = WienerNsLumaFilter {
                        width: sub.width,
                        height: sub.height,
                        output_stride,
                        bit_depth: self.bit_depth,
                        coeffs_by_class: coeffs,
                        subclasses: None,
                    };
                    let padded_source =
                        WienerNsLumaPaddedSource::from_rows(rows, col + x, sub.width, sub.height)
                            .map_err(lr_window_error)?;
                    let source = &padded_source;
                    with_reusable_scratch(&WIENER_NS_LUMA_SCRATCH, |scratch| {
                        if let Some(cells) = cell_subclass_map {
                            wiener_ns_filter_luma_block_padded_cells_into_with(
                                backend, output, &params, source, cells, scratch,
                            )
                        } else {
                            wiener_ns_filter_luma_block_padded_into_with(
                                backend, output, &params, source, scratch,
                            )
                        }
                    })
                    .map_err(lr_window_error)
                },
            )
        })?;
        self.preserve_lossless_lr_samples(PlaneId::Y, &block, curr_luma, output, output_stride)
    }

    fn preserve_lossless_lr_samples<T: ReconSample>(
        &self,
        plane_id: PlaneId,
        block: &WienerNsLrSourceBlock,
        curr_plane: FramePlane<'_, T>,
        output: &mut [T],
        output_stride: usize,
    ) -> Result<()> {
        let Some(lossless_grid) = self.lossless_grid else {
            return Ok(());
        };
        let (sub_x, sub_y) = self.plane_subsampling(plane_id);
        for row in 0..block.height {
            let y = block
                .y
                .checked_add(row)
                .ok_or_else(super::lr_pipeline_state_error)?;
            let source = curr_plane
                .row(y)
                .ok_or_else(super::lr_pipeline_state_error)?;
            let start = row
                .checked_mul(output_stride)
                .ok_or_else(super::lr_pipeline_state_error)?;
            let filtered = output
                .get_mut(start..start + block.width)
                .ok_or_else(super::lr_pipeline_state_error)?;
            let mut col = 0;
            while col < block.width {
                let x = block.x + col;
                let next = (((((x << sub_x) / MI_SIZE + 1) * MI_SIZE) >> sub_x) - block.x)
                    .clamp(col + 1, block.width);
                if lossless_grid.plane_sample_lossless(plane_id, x, y, sub_x, sub_y) {
                    let kept = source
                        .get(x..x + next - col)
                        .ok_or_else(super::lr_pipeline_state_error)?;
                    filtered[col..next].copy_from_slice(kept); // splot-copy-ok: lossless samples skip loop restoration
                }
                col = next;
            }
        }
        Ok(())
    }

    fn plane_subsampling(&self, plane_id: PlaneId) -> (usize, usize) {
        match plane_id {
            PlaneId::Y => (0, 0),
            PlaneId::U | PlaneId::V => (
                usize::from(self.pixel_format.subsampling_x()),
                usize::from(self.pixel_format.subsampling_y()),
            ),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn luma_lr_cell_subclasses<'a, T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        block: &WienerNsLrSourceBlock,
        window: &LrSourceRows<'_, T>,
        qindex: u32,
        num_classes: usize,
        filter_set_index: usize,
        cell_subclasses: &'a mut Vec<u8>,
    ) -> Result<&'a [u8]> {
        let cell_cols = block.width.div_ceil(MI_SIZE).max(1);
        let cell_rows = block.height.div_ceil(MI_SIZE).max(1);
        let Some(tx_skip_grid) = self.tx_skip_grid else {
            return Err(super::lr_pipeline_state_error());
        };
        let tile_start_y = mi_to_luma_start_recon(block.tile_mi_row_start, "luma LR tile start y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let tile_end_y = mi_to_luma_end_recon(block.tile_mi_row_end, "luma LR tile end y")
            .map_err(|_| super::lr_pipeline_state_error())?;
        let subclass_table =
            pc_wiener_subclass_table(num_classes, filter_set_index).map_err(lr_window_error)?;
        let padded_source = PcWienerClassifyPaddedSource::from_rows(
            &window.rows[..window.len],
            0,
            window.origin_x,
            window.origin_y,
            self.bit_depth,
        )
        .map_err(lr_window_error)?;
        let last_x = cell_cols
            .checked_sub(1)
            .and_then(|last| last.checked_mul(MI_SIZE))
            .and_then(|span| block.x.checked_add(span))
            .ok_or_else(super::lr_pipeline_state_error)?;
        let block_end_x = super::super::pc_wiener_block_end_x(block, (last_x >> 6) << 6)
            .map_err(|_| super::lr_pipeline_state_error())?;
        let params = PcWienerClassifyParams {
            x: usize_to_isize_recon(block.x, "luma LR PC-Wiener x")
                .map_err(|_| super::lr_pipeline_state_error())?,
            y: usize_to_isize_recon(block.y, "luma LR PC-Wiener y")
                .map_err(|_| super::lr_pipeline_state_error())?,
            bit_depth: self.bit_depth,
            base_q_idx: qindex,
            block_start_x: (block.x >> 6) << 6,
            block_end_x,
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
                &padded_source,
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

#[cfg(test)]
#[path = "final_filters_direct_tests.rs"]
mod direct_tests;
