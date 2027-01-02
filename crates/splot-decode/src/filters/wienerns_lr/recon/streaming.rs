// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Incremental SB-row filter state streamed from `TileParser` to `OwnedFilterSetup`.

use parking_lot::Mutex;
use splot_core::headers::frame::FrameHeaderCore;
use splot_recon::PlaneId;
use std::sync::Arc;

use crate::Result;
use crate::bitstream::tile_payload::{WienerNsLrSourceBlock, WienerNsLrUnitFilter};
use crate::filters::{
    bru::BruModeMap,
    ccso::CcsoUnitGrid,
    cdef::{CDEF_UNIT_UNSET, CdefSkipGrid, CdefUnitGrid},
    deblock::DeblockBlock,
    gdf::GdfBlockGrid,
    lossless::LosslessBlockGrid,
    wienerns_lr::{
        FrameFilterRecords, WIENERNS_LR_TX_SKIP_UNWRITTEN, WienerNsLrTxSkipGrid,
        WienerNsLrTxSkipTransformRecord, lr_uses_tx_skip, write_cdef_skip_record,
        write_wienerns_lr_tx_skip_record,
    },
};

use super::{bru_audit, final_filters, lr_pipeline_state_error};

const MI_SIZE: usize = 4;
const CDEF_UNIT_MI: usize = 16;

type StreamInitialConfig = (
    bool,
    Option<crate::filters::ccso::CcsoFrameConfig>,
    Option<Arc<BruModeMap>>,
    bool,
);
type StreamSnapshotResult = Option<StripeFilterSnapshot>;

gen_structs! {
    pub(crate) struct StripeFilterSnapshot {
        pub(super) cdef_grid: Option<CdefUnitGrid>, pub(super) cdef_skip_grid: Option<CdefSkipGrid>,
        pub(super) ccso_grid: Option<CcsoUnitGrid>, pub(super) gdf_grid: Option<GdfBlockGrid>,
        pub(super) tx_skip_grid: Option<WienerNsLrTxSkipGrid>, pub(super) lossless_grid: Option<LosslessBlockGrid>,
        pub(super) lr_source_blocks: Vec<WienerNsLrSourceBlock>, pub(super) lr_plane_ends: [usize; 2],
        pub(super) lr_unit_filters: Vec<WienerNsLrUnitFilter>,
    }
    pub(super) struct FinalizedGrids {
        pub(super) cdef_grid: Option<CdefUnitGrid>, pub(super) cdef_skip_grid: Option<CdefSkipGrid>,
        pub(super) ccso_grid: Option<Arc<CcsoUnitGrid>>, pub(super) gdf_grid: Option<GdfBlockGrid>,
        pub(super) tx_skip_grid: Option<WienerNsLrTxSkipGrid>, pub(super) lossless_grid: Option<LosslessBlockGrid>,
        pub(super) lr_source_blocks: Vec<WienerNsLrSourceBlock>, pub(super) lr_plane_ends: [usize; 2],
        pub(super) lr_max_block_height: usize, pub(super) lr_unit_filters: Vec<WienerNsLrUnitFilter>,
    }
    pub(crate) struct StreamingFilterState {
        inner: Mutex<StreamingInner>,
        finalized: std::sync::OnceLock<FinalizedGrids>,
    }
    struct StreamingInner {
        mi_rows: usize, mi_cols: usize, subsampling: (usize, usize), bru_modes: Option<Arc<BruModeMap>>,
        cdef_grid: Option<CdefUnitGrid>, gdf_grid: Option<GdfBlockGrid>, ccso_grid: Option<CcsoUnitGrid>,
        sb_reuse_ccso: [bool; 3], lossless_grid: Option<LosslessBlockGrid>,
        need_cdef_skip: bool, need_tx_skip: bool, derive_coded_from_deblock: bool,
        cdef_skip_raw: Vec<u8>, tx_skip_grid: Option<WienerNsLrTxSkipGrid>, populated_tx_skip: usize,
        lr_plane_blocks: [Vec<WienerNsLrSourceBlock>; 3], lr_unit_filters: Vec<WienerNsLrUnitFilter>,
        bru_audit: bru_audit::Capture, finalized_records: Option<FrameFilterRecords>,
    }
}

def_fns! {
    fn reuse_vec[T: Clone](mut v: Vec<T>, len: usize, val: T, context: &'static str) -> Result<Vec<T>> => {
        v.clear();
        v.try_reserve(len).map_err(|_| crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context }))?;
        v.resize(len, val);
        Ok(v)
    };
    fn build_cdef_skip(need: bool, raw: Vec<u8>, need_tx: bool, (mi_rows, mi_cols): (usize, usize), start: usize, win_rows: Option<usize>) -> Result<Option<CdefSkipGrid>> => {
        if !need { return Ok(None); }
        let vals = if need_tx { raw } else { let mut v = raw; for b in &mut v { *b = u8::from((*b & 0x55) == 0); } v };
        match win_rows { Some(wr) => CdefSkipGrid::from_8x8_window(mi_rows, mi_cols, start, wr, vals), None => CdefSkipGrid::from_8x8(mi_rows, mi_cols, vals) }.map(Some).map_err(|_| lr_pipeline_state_error())
    };
}

impl StreamingFilterState {
    def_fns! {
        pub(crate) fn new(mi_rows: usize, mi_cols: usize, subsampling: (usize, usize), core: &FrameHeaderCore, gdf_active_info: Option<(usize, usize, usize)>, ccso_info: Option<super::super::tx_records::ccso::CcsoStreamInfo>, records: &mut FrameFilterRecords) -> Result<Self> => {
            let err = lr_pipeline_state_error;
            let mul = |a: usize, b: usize| a.checked_mul(b).ok_or_else(err);
            let lossless_grid = if core.lossless_info.as_ref().is_some_and(|l| l.has_lossless_segment) {
                Some(LosslessBlockGrid::new_reusing((mi_rows, mi_cols), core::mem::take(&mut records.lossless_cells))?)
            } else { None };
            let cdef_grid = if core.cdef_params.as_ref().is_some_and(|c| c.cdef_frame_enable) {
                let (ur, uc) = (mi_rows.div_ceil(CDEF_UNIT_MI), mi_cols.div_ceil(CDEF_UNIT_MI));
                Some(CdefUnitGrid::new(ur, uc, reuse_vec(core::mem::take(&mut records.cdef_grid_values), mul(ur, uc)?, CDEF_UNIT_UNSET, "CDEF unit grid")?).map_err(|_| err())?)
            } else { None };
            let gdf_grid = if let Some((bs, rows, cols)) = gdf_active_info {
                Some(GdfBlockGrid::new(bs, rows, cols, reuse_vec(core::mem::take(&mut records.gdf_grid_values), mul(rows, cols)?, 0u8, "GDF block grid")?).ok_or_else(err)?)
            } else { None };
            let (ccso_grid, sb_reuse_ccso) = if let Some((shift, pe, sb_reuse, rows, cols)) = ccso_info {
                let len = mul(rows, cols)?;
                let mut blocks = std::array::from_fn(|_| Vec::new());
                for b in &mut blocks { *b = reuse_vec(Vec::new(), len, 0u8, "CCSO block grid")?; }
                (Some(CcsoUnitGrid::new(true, shift, pe, blocks, rows, cols).map_err(|_| err())?), sb_reuse)
            } else { (None, [false; 3]) };
            let (need_cdef_skip, need_tx_skip) = (core.cdef_params.as_ref().is_some_and(|c| c.cdef_on_skip_txfm_frame_enable == Some(false)), lr_uses_tx_skip(core));
            let derive_coded_from_deblock = !super::super::FilterRecordNeeds::from_frame(core).record_coded_skip;
            let cdef_skip_raw = if need_cdef_skip { reuse_vec(core::mem::take(&mut records.cdef_skip_grid_values), mul(mi_rows.div_ceil(2), mi_cols.div_ceil(2))?, u8::from(need_tx_skip), "CDEF skip grid")? } else { Vec::new() };
            let tx_skip_grid = if need_tx_skip {
                Some(WienerNsLrTxSkipGrid::from_raw(mi_rows, mi_cols, reuse_vec(core::mem::take(&mut records.tx_skip_grid_values), mul(mi_rows, mi_cols)?, WIENERNS_LR_TX_SKIP_UNWRITTEN, "WienerNS LR transform-skip grid")?).map_err(|_| err())?)
            } else { None };
            Ok(Self {
                inner: Mutex::new(StreamingInner {
                    mi_rows, mi_cols, subsampling, bru_modes: records.bru_modes.clone(), cdef_grid, gdf_grid, ccso_grid, sb_reuse_ccso, lossless_grid,
                    need_cdef_skip, need_tx_skip, derive_coded_from_deblock, cdef_skip_raw, tx_skip_grid, populated_tx_skip: 0,
                    lr_plane_blocks: Default::default(), lr_unit_filters: Vec::new(), bru_audit: bru_audit::Capture::new(),
                    finalized_records: None,
                }),
                finalized: std::sync::OnceLock::new(),
            })
        };
        pub(super) fn finalized(&self) -> Option<&FinalizedGrids> => self.finalized.get();
        pub(super) fn initial_config(&self, core: &FrameHeaderCore, bit_depth: splot_recon::BitDepth, gdf_ref: Option<crate::filters::gdf::GdfReferenceContext>) -> Result<StreamInitialConfig> => {
            let inner = self.inner.lock();
            let (gdf, ccso) = self.finalized.get().map_or((inner.gdf_grid.as_ref(), inner.ccso_grid.as_ref()), |f| (f.gdf_grid.as_ref(), f.ccso_grid.as_deref()));
            let gdf_active = crate::filters::gdf::is_active(core, gdf, bit_depth, gdf_ref)?;
            let ccso_config = ccso.map(|g| crate::filters::ccso::prepare_ccso(core, g, bit_depth, inner.subsampling)).transpose().map_err(|e| super::ccso_filter_error(&e))?;
            Ok((gdf_active, ccso_config, inner.bru_modes.clone(), ccso.is_some()))
        };
        pub(crate) fn load_reused_ccso(&self, reused: [Option<&CcsoUnitGrid>; 3]) -> Result<()> => {
            if self.finalized.get().is_some() { return Ok(()); }
            let mut inner = self.inner.lock();
            let reuse = inner.sb_reuse_ccso;
            let Some(grid) = inner.ccso_grid.as_mut() else { return Ok(()); };
            for (p, src) in reused.into_iter().enumerate() {
                if !reuse[p] { continue; }
                let blocks = src.and_then(|s| s.plane_blocks(p)).ok_or_else(lr_pipeline_state_error)?;
                grid.load_plane_blocks(p, blocks).map_err(|_| lr_pipeline_state_error())?;
            }
            Ok(())
        };
        pub(crate) fn publish_sb_row_states(&self, luma_deblock: &[DeblockBlock], chroma_deblock: &[DeblockBlock], tx_records: &[WienerNsLrTxSkipTransformRecord], (cdef_state, flushed_cdef): (&super::super::tx_records::CdefState, &mut usize), (gdf_state, flushed_gdf): (&super::super::tx_records::gdf::GdfState, &mut usize), (ccso_state, flushed_ccso): (&super::super::tx_records::ccso::CcsoState, &mut usize), parsed_mi_end: usize, lr_blocks: Vec<WienerNsLrSourceBlock>, lr_filters: Vec<WienerNsLrUnitFilter>) -> Result<()> => {
            let mut inner = self.inner.lock();
            if let Some(lossless) = inner.lossless_grid.as_mut() && (!luma_deblock.is_empty() || !chroma_deblock.is_empty()) {
                lossless.paint(luma_deblock, chroma_deblock);
            }
            inner.paint_tx_skip_batch(tx_records, luma_deblock)?;
            let cdef_end = cdef_state.stream_unit_range(parsed_mi_end);
            if let Some(grid) = inner.cdef_grid.as_mut() {
                for r in *flushed_cdef..cdef_end { if let Some((row, col, src)) = cdef_state.stream_row(r) { grid.write_tile_row(row, col, src); } }
            }
            *flushed_cdef = (*flushed_cdef).max(cdef_end);
            let gdf_end = gdf_state.stream_unit_range(parsed_mi_end);
            if let Some(grid) = inner.gdf_grid.as_mut() {
                for r in *flushed_gdf..gdf_end { if let Some((row, col, src)) = gdf_state.stream_row(r) { grid.write_tile_row(row, col, src); } }
            }
            *flushed_gdf = (*flushed_gdf).max(gdf_end);
            let (reuse, ccso_end) = (inner.sb_reuse_ccso, ccso_state.stream_unit_range(parsed_mi_end));
            if let Some(grid) = inner.ccso_grid.as_mut() {
                for r in *flushed_ccso..ccso_end {
                    for (p, &reused) in reuse.iter().enumerate() {
                        if !reused && let Some((row, col, src)) = ccso_state.stream_row(p, r) { grid.write_tile_row(p, row, col, src); }
                    }
                }
            }
            *flushed_ccso = (*flushed_ccso).max(ccso_end);
            if !lr_blocks.is_empty() || !lr_filters.is_empty() {
                let base = u32::try_from(inner.lr_unit_filters.len()).map_err(|_| lr_pipeline_state_error())?;
                let total = inner.lr_unit_filters.len() + lr_filters.len();
                if lr_blocks.iter().filter_map(|b| b.unit_filter_index).any(|i| base as usize + i as usize >= total) {
                    return Err(lr_pipeline_state_error());
                }
                inner.lr_unit_filters.extend(lr_filters);
                for mut b in lr_blocks {
                    if let Some(i) = &mut b.unit_filter_index { *i += base; }
                    if usize::from(b.plane) < 3 {
                        inner.bru_audit.push(b);
                        inner.lr_plane_blocks[usize::from(b.plane)].push(b);
                    }
                }
            }
            Ok(())
        };
        pub(super) fn snapshot_or_finalized(&self, range: (usize, usize), tile_edges: [bool; 2]) -> Result<StreamSnapshotResult> => {
            if self.finalized.get().is_some() { return Ok(None); }
            let (mi_rows, mi_cols, subsampling, bru_modes, need_cdef_skip, need_tx_skip, skip_slice, per_plane_raw, cdef_grid, ccso_grid, gdf_grid, tx_skip_base, lossless_grid, all_filters) = {
                let inner = self.inner.lock();
                if self.finalized.get().is_some() { return Ok(None); }
                let (mi_rows, mi_cols, sub_y) = (inner.mi_rows, inner.mi_cols, inner.subsampling.1);
                let (row_start, row_end) = ((range.0 / MI_SIZE).saturating_sub(4), (range.1.div_ceil(MI_SIZE) + 2 + 2 * usize::from(tile_edges[1])).min(mi_rows));
                let (even_start, b_cols) = (row_start & !1, mi_cols.div_ceil(2));
                let skip_slice = if inner.need_cdef_skip { inner.cdef_skip_raw.get((even_start / 2) * b_cols..row_end.div_ceil(2) * b_cols).unwrap_or(&[]).to_vec() } else { Vec::new() };
                let mut all_filters = Vec::new();
                let per_plane_raw: [Vec<WienerNsLrSourceBlock>; 3] = core::array::from_fn(|p| {
                    let shift = usize::from(p != 0) * sub_y;
                    let (sy, ey) = (range.0 >> shift, range.1.div_ceil(1 << shift));
                    inner.lr_plane_blocks[p].iter().filter(|b| b.y < ey && b.y.saturating_add(b.height) > sy).map(|b| {
                        let y = b.y.max(sy);
                        let unit_filter_index = b.unit_filter_index.and_then(|i| inner.lr_unit_filters.get(i as usize).copied().and_then(|f| { let idx = u32::try_from(all_filters.len()).ok()?; all_filters.push(f); Some(idx) }));
                        WienerNsLrSourceBlock { y, height: b.y.saturating_add(b.height).min(ey) - y, unit_filter_index, ..*b }
                    }).collect()
                });
                let tx_skip_base = (!per_plane_raw[0].is_empty()).then(|| inner.tx_skip_grid.as_ref().map(|g| g.window_slice(row_start, row_end))).flatten();
                (
                    mi_rows, mi_cols, inner.subsampling, inner.bru_modes.clone(), inner.need_cdef_skip, inner.need_tx_skip,
                    (even_start, row_end - even_start, skip_slice), per_plane_raw,
                    inner.cdef_grid.as_ref().map(|g| g.window_slice(row_start, row_end)), inner.ccso_grid.as_ref().map(|g| g.window_slice(row_start, row_end)),
                    inner.gdf_grid.as_ref().map(|g| g.window_slice(row_start, row_end)), tx_skip_base,
                    inner.lossless_grid.as_ref().map(|g| g.window_slice(even_start, row_end)), all_filters,
                )
            };
            let cdef_skip_grid = build_cdef_skip(need_cdef_skip, skip_slice.2, need_tx_skip, (mi_rows, mi_cols), skip_slice.0, Some(skip_slice.1))?;
            let (mut lr_source_blocks, mut lr_plane_ends) = (Vec::new(), [0usize; 2]);
            for (p, raw_sb) in per_plane_raw.into_iter().enumerate() {
                let mut sb = final_filters::filter_lr_source_blocks_for_bru(raw_sb, bru_modes.as_deref(), subsampling)?;
                final_filters::sort_lr_source_blocks(&mut sb);
                lr_source_blocks.extend(sb);
                if p < 2 { lr_plane_ends[p] = lr_source_blocks.len(); }
            }
            let tx_skip_grid = if lr_plane_ends[0] > 0 { tx_skip_base } else { None };
            let lr_unit_filters = if lr_source_blocks.iter().any(|b| b.unit_filter_index.is_some()) { all_filters } else { Vec::new() };
            Ok(Some(StripeFilterSnapshot {
                cdef_grid, cdef_skip_grid, ccso_grid, gdf_grid, tx_skip_grid, lossless_grid,
                lr_source_blocks, lr_plane_ends, lr_unit_filters,
            }))
        };
        pub(crate) fn finalize(&self, core: &FrameHeaderCore, disable_across: bool, mut full_records: FrameFilterRecords, ccso_grid: Option<Arc<CcsoUnitGrid>>) -> Result<()> => {
            let mut inner = self.inner.lock();
            if self.finalized.get().is_some() { return Ok(()); }
            if (inner.need_cdef_skip || inner.need_tx_skip) && inner.populated_tx_skip != inner.mi_rows.checked_mul(inner.mi_cols).ok_or_else(lr_pipeline_state_error)? {
                return Err(lr_pipeline_state_error());
            }
            let raw_skip = core::mem::take(&mut inner.cdef_skip_raw);
            let cdef_skip_grid = build_cdef_skip(inner.need_cdef_skip, raw_skip, inner.need_tx_skip, (inner.mi_rows, inner.mi_cols), 0, None)?;
            let mut raw_blocks = Vec::new();
            for pb in &mut inner.lr_plane_blocks { raw_blocks.append(pb); }
            let mut bru_audit = core::mem::take(&mut inner.bru_audit);
            let lr_blocks = bru_audit.finish((core, disable_across), (inner.mi_rows, inner.mi_cols), inner.bru_modes.as_deref(), inner.gdf_grid.as_ref(), inner.subsampling, raw_blocks)?;
            let (lr_source_blocks, lr_plane_ends) = final_filters::lr_source_blocks_by_plane(lr_blocks);
            let (lr_max_block_height, lr_unit_filters) = (lr_source_blocks.iter().map(|b| b.height).max().unwrap_or(0), core::mem::take(&mut inner.lr_unit_filters));
            let ccso_grid = ccso_grid.or_else(|| inner.ccso_grid.take().map(Arc::new));
            let _ = self.finalized.set(FinalizedGrids {
                cdef_grid: inner.cdef_grid.take(), cdef_skip_grid, ccso_grid, gdf_grid: inner.gdf_grid.take(),
                tx_skip_grid: inner.tx_skip_grid.take(), lossless_grid: inner.lossless_grid.take(),
                lr_source_blocks, lr_plane_ends, lr_max_block_height, lr_unit_filters,
            });
            full_records.cdef_units = None;
            inner.finalized_records = Some(full_records);
            Ok(())
        };
        pub(super) fn into_finalized_records(mut self) -> Option<FrameFilterRecords> => {
            let mut recs = self.inner.get_mut().finalized_records.take()?;
            if let Some(fg) = self.finalized.take() {
                if let Some(g) = fg.cdef_grid { recs.cdef_grid_values = g.into_values(); }
                if let Some(g) = fg.gdf_grid { recs.gdf_grid_values = g.into_values(); }
                if let Some(g) = fg.tx_skip_grid { recs.tx_skip_grid_values = g.into_values(); }
                if let Some(g) = fg.cdef_skip_grid { recs.cdef_skip_grid_values = g.into_values(); }
                if let Some(g) = fg.lossless_grid { recs.lossless_cells = g.into_cells(); }
                (recs.lr_source_blocks, recs.lr_unit_filters) = (fg.lr_source_blocks, fg.lr_unit_filters);
            }
            Some(recs)
        };
        pub(super) fn take_records_only(&self) -> Option<FrameFilterRecords> => self.inner.lock().finalized_records.take();
    }
}

impl StreamingInner {
    def_fns! {
        fn paint_tx_skip_batch(&mut self, batch: &[WienerNsLrTxSkipTransformRecord], luma_deblock: &[DeblockBlock]) -> Result<()> => {
            if (!self.need_cdef_skip && !self.need_tx_skip) || (batch.is_empty() && (!self.derive_coded_from_deblock || luma_deblock.is_empty())) { return Ok(()); }
            let ((rows, cols), b_cols) = ((self.mi_rows, self.mi_cols), self.mi_cols.div_ceil(2));
            for record in batch.iter().copied().chain(self.derive_coded_from_deblock.then(|| luma_deblock.iter().filter(|b| !b.skipped()).map(DeblockBlock::coded_skip)).into_iter().flatten()) {
                let (row, col) = (usize::from(record.row), usize::from(record.col));
                if record.rows == 0 || record.cols == 0 || row >= rows || col >= cols { return Err(lr_pipeline_state_error()); }
                let (r_end, c_end) = (row.saturating_add(usize::from(record.rows)).min(rows), col.saturating_add(usize::from(record.cols)).min(cols));
                if let Some(tx_grid) = self.tx_skip_grid.as_mut() {
                    self.populated_tx_skip += write_wienerns_lr_tx_skip_record(cols, (row, col, r_end, c_end), u8::from(record.skip_flag || record.empty), tx_grid.values_mut()).map_err(|_| lr_pipeline_state_error())?;
                    if self.need_cdef_skip && !record.skip_flag {
                        let (br0, br1, c0, c1) = (row / 2, (r_end - 1) / 2, col / 2, (c_end - 1) / 2 + 1);
                        for br in br0..=br1 { self.cdef_skip_raw[br * b_cols + c0..br * b_cols + c1].fill(0); }
                    }
                } else if self.need_cdef_skip {
                    self.populated_tx_skip += write_cdef_skip_record(b_cols, (row, col, r_end, c_end), record.skip_flag, &mut self.cdef_skip_raw).map_err(|_| lr_pipeline_state_error())?;
                }
            }
            Ok(())
        };
    }
}
