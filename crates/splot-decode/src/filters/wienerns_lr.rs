// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{prelude::*, u8x32};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::{LoopRestorationSourceBounds, ReconError, Result as ReconResult};

use crate::error::{DecodeError, Result};

pub(crate) const WIENERNS_LR_TX_SKIP_UNWRITTEN: u8 = u8::MAX;

pub(crate) mod intrabc_mv_valid;
pub mod intrabc_records;
pub mod intrabc_ref_mv_stack;
pub mod recon;
pub mod tx_records;

pub(crate) use self::recon::chroma_transform_deblock_block;

pub fn recon_final_filter_sink<T: splot_recon::ReconSample>(
    workspace: splot_recon::CurrentFrameWorkspace<T>,
    luma_width: usize,
    luma_height: usize,
    bit_depth: splot_recon::BitDepth,
) -> recon::WienerNsLrReconSink<T> {
    recon::WienerNsLrReconSink::for_final_filtering(workspace, luma_width, luma_height, bit_depth)
}
pub use self::tx_records::WienerNsLrTxSkipTransformRecord;

gen_structs! {
    #[derive(Clone, Copy)]
    pub struct FilterRecordNeeds { pub(crate) deblock: bool, pub(crate) tx_skip: bool, pub(crate) record_coded_skip: bool }
    #[derive(Default)]
    pub struct FrameFilterRecords {
        pub deblock_blocks: Vec<crate::filters::deblock::DeblockBlock>,
        pub chroma_deblock_blocks: crate::filters::deblock::ChromaDeblockRecords,
        pub(crate) direct_deblock_facts: Option<crate::filters::deblock::DirectDeblockFacts>,
        pub(crate) skip_deblock_blocks: bool,
        pub tx_skip_records: Vec<WienerNsLrTxSkipTransformRecord>,
        pub lr_source_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
        pub lr_unit_filters: Vec<crate::bitstream::tile_payload::WienerNsLrUnitFilter>,
        pub(crate) stripes: FilterStripeLists, pub(crate) deblock_grids: crate::filters::deblock::DeblockGridStorage,
        pub(crate) buffers: Option<std::sync::Arc<crate::support::decode_buffers::DecodeBuffers>>,
        pub cdef_grid_values: Vec<u8>, pub(crate) gdf_grid_values: Vec<u8>,
        pub(crate) cdef_strengths: Vec<crate::filters::cdef::CdefFrameParams>, pub(crate) cdef_units: Option<Box<[Option<splot_recon::CdefUnitFilters>; 8]>>,
        pub tx_skip_grid_values: Vec<u8>, pub cdef_skip_grid_values: Vec<u8>, pub lossless_cells: Vec<u8>,
        pub(crate) lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
        /// Spent stripe input windows, for the next filter phase to fill.
        pub filter_windows: Vec<splot_recon::RetiredFramePlanes>,
        /// The frame's `BruModes`, `None` when `use_bru == 0`.
        pub bru_modes: Option<std::sync::Arc<crate::filters::bru::BruModeMap>>,
    }
    #[derive(Default)]
    pub(crate) struct FilterStripeLists { pub(crate) ranges: Vec<(usize, usize)>, pub(crate) lifecycles: Vec<recon::StripeLifecycle> }
}

impl FilterRecordNeeds {
    pub const ALL: Self = Self {
        deblock: true,
        tx_skip: true,
        record_coded_skip: true,
    };
    def_fns! {
        pub(crate) fn from_frame(core: &splot_core::headers::frame::FrameHeaderCore) -> Self => {
            let deblock = core.deblocking_filter_params.as_ref().is_some_and(|f| f.apply_deblocking_filter != [false; 4])
                || core.lossless_info.as_ref().is_some_and(|i| i.has_lossless_segment);
            let tx_skip = core.cdef_params.as_ref().is_some_and(|c| c.cdef_on_skip_txfm_frame_enable == Some(false)) || lr_uses_tx_skip(core);
            Self { deblock, tx_skip, record_coded_skip: tx_skip && !deblock }
        };
        pub(crate) const fn any(self) -> bool => self.deblock || self.tx_skip;
        pub(crate) fn record_luma(self, blocks: &mut Vec<crate::filters::deblock::DeblockBlock>, skips: &mut Vec<WienerNsLrTxSkipTransformRecord>, block: crate::filters::deblock::DeblockBlock) => {
            if self.record_coded_skip { skips.push(block.coded_skip()); }
            if self.deblock { blocks.push(block); }
        };
    }
}

impl Default for FilterRecordNeeds {
    fn default() -> Self {
        Self::ALL
    }
}

impl FrameFilterRecords {
    def_fns! {
        pub(crate) fn clear(&mut self) => {
            self.deblock_blocks.clear(); self.chroma_deblock_blocks.clear();
            self.direct_deblock_facts = None; self.skip_deblock_blocks = false;
            if let Some(grid) = self.lossless_grid.take() { self.lossless_cells = grid.into_cells(); }
            self.tx_skip_records.clear(); self.lr_source_blocks.clear(); self.lr_unit_filters.clear();
        };
        pub(crate) fn arm_frame(&mut self, mi_rows: usize, mi_cols: usize, core: &splot_core::headers::frame::FrameHeaderCore, chroma: splot_core::headers::sequence::ChromaFormatIdc, arm_direct: bool) -> Result<()> => {
            self.skip_deblock_blocks = core.deblocking_filter_params.is_none_or(|f| f.apply_deblocking_filter == [false; 4]);
            if self.tx_skip_records.capacity() == 0 && FilterRecordNeeds::from_frame(core).tx_skip {
                let _ = self.tx_skip_records.try_reserve(mi_rows.saturating_mul(mi_cols).div_ceil(16));
            }
            if core.lossless_info.as_ref().is_some_and(|l| l.has_lossless_segment) {
                self.lossless_grid = Some(crate::filters::lossless::LosslessBlockGrid::new_reusing((mi_rows, mi_cols), core::mem::take(&mut self.lossless_cells))?);
            }
            if arm_direct && let Some(df) = core.deblocking_filter_params
                && let Some(facts) = crate::filters::deblock::DirectDeblockFacts::new(mi_rows, mi_cols, df, crate::filters::deblock::chroma_subsampling(chroma))
            {
                if !self.deblock_grids.has_storage() && let Some(pool) = &self.buffers { self.deblock_grids = pool.take_deblock_grids(); }
                facts.init_facts(&mut self.deblock_grids.facts).map_err(|err| recon::deblock_prepare_error(&err))?;
                self.direct_deblock_facts = Some(facts);
            }
            Ok(())
        };
    }
}

def_fns! {
    pub(crate) fn lr_uses_tx_skip(core: &splot_core::headers::frame::FrameHeaderCore) -> bool => {
        use splot_core::headers::frame::FrameRestorationType as Frt;
        core.lr_params.as_ref().and_then(|lr| lr.planes.first()).is_some_and(|p| {
            matches!(p.restoration_type, Frt::PcWiener | Frt::Switchable)
                || (p.restoration_type == Frt::WienerNonsep && p.frame_filters_on && p.num_filter_classes.is_some_and(|n| n > 1))
        })
    };
    pub(crate) fn selectable_symbol_read_error(offset: ByteOffset, spec_section: &'static str) -> DecodeError =>
        crate::pipeline::malformed_tile_payload(offset, spec_section, "selectable transform-record syntax read failed");
    pub(crate) fn frame_sb_size4(sequence: &SequenceHeader, frame_is_intra: bool) -> usize =>
        crate::tile::frame_superblock_h4(sequence.partition.seq_sb_size(), frame_is_intra);
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WienerNsLrTxSkipLookup {
    pub(crate) row: usize,
    pub(crate) col: usize,
}

gen_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct WienerNsLrTxSkipGrid { rows: usize, cols: usize, row_offset: usize, values: Vec<u8> }
}

impl WienerNsLrTxSkipGrid {
    #[cfg(test)]
    pub(crate) fn lookup(&self, lookup: WienerNsLrTxSkipLookup) -> ReconResult<i32> {
        if lookup.row >= self.rows || lookup.col >= self.cols {
            return Err(ReconError::InvalidBounds {
                context: "LrTxSkip grid lookup",
            });
        }
        let index = lookup.row * self.cols + lookup.col;
        let Some(value) = self.values.get(index) else {
            return Err(ReconError::BufferLengthMismatch {
                expected: index + 1,
                actual: self.values.len(),
            });
        };
        Ok(i32::from(*value))
    }

    def_fns! {
        /// Row `row` from column `col` to its end, checked to hold `len` values.
        #[inline]
        pub fn run(&self, row: usize, col: usize, len: usize) -> ReconResult<&[u8]> =>
            row.checked_sub(self.row_offset).filter(|&lr| lr < self.rows && col.checked_add(len).is_some_and(|e| e <= self.cols))
                .and_then(|lr| self.values.get(lr.checked_mul(self.cols)?.checked_add(col)?..lr.checked_mul(self.cols)?.checked_add(self.cols)?))
                .ok_or(ReconError::InvalidBounds { context: "LrTxSkip grid lookup" });
        pub(crate) fn window_slice(&self, row_start: usize, row_end: usize) -> Self => {
            let (s, e) = (row_start.min(self.rows), row_end.min(self.rows));
            let values = self.values.get(s * self.cols..e * self.cols).unwrap_or(&[]).to_vec();
            Self { rows: e - s, cols: self.cols, row_offset: s, values }
        };
        pub(crate) fn from_raw(rows: usize, cols: usize, values: Vec<u8>) -> ReconResult<Self> => {
            let expected = rows.checked_mul(cols).ok_or(ReconError::InvalidBounds { context: "LrTxSkip grid dimensions" })?;
            if values.len() != expected { return Err(ReconError::BufferLengthMismatch { expected, actual: values.len() }); }
            Ok(Self { rows, cols, row_offset: 0, values })
        };
        pub(crate) fn values_mut(&mut self) -> &mut [u8] => &mut self.values;
        pub(crate) fn into_values(self) -> Vec<u8> => self.values;
    }
}

def_fns! {
    fn map_skip_grid[const CLAMP: bool](backend: SimdBackend, values: &mut [u8]) => splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        let (one, zero, mask55) = (u8x32::splat(simd, 1), u8x32::splat(simd, 0), u8x32::splat(simd, 0x55));
        let apply = |v: u8x32<_>| if CLAMP { v.min(one) } else { (v & mask55).simd_eq(zero).select(one, zero) };
        let (chunks, tail) = values.as_chunks_mut::<32>();
        for chunk in chunks { apply(u8x32::from_slice(simd, chunk)).store_slice(chunk); }
        if !tail.is_empty() {
            let mut pad = [0u8; 32];
            pad[..tail.len()].copy_from_slice(tail);
            tail.copy_from_slice(&apply(u8x32::simd_from(simd, pad)).to_array()[..tail.len()]);
        }
    }));
    pub(crate) fn clamp_skip_grid_ones(backend: SimdBackend, values: &mut [u8]) => map_skip_grid::<true>(backend, values);
    pub(crate) fn finalize_cdef_skip_mask(backend: SimdBackend, values: &mut [u8]) => map_skip_grid::<false>(backend, values);
    fn derive_cdef_skip_grid(backend: SimdBackend, rows: usize, cols: usize, records: &[WienerNsLrTxSkipTransformRecord], mut values: Vec<u8>, lr: Option<Vec<u8>>) -> ReconResult<(crate::filters::cdef::CdefSkipGrid, Option<WienerNsLrTxSkipGrid>)> => {
        let b_cols = cols.div_ceil(2);
        let (expected, len_8x8) = rows.checked_mul(cols).filter(|&n| n > 0).zip(rows.div_ceil(2).checked_mul(b_cols)).ok_or(ReconError::InvalidBounds { context: "CDEF skip grid dimensions" })?;
        reserve_skip_grid(&mut values, len_8x8, u8::from(lr.is_some()), "CDEF skip grid")?;
        let lr = if let Some(lr_values) = lr {
            let mut lr = write_tx_skip_grid(rows, cols, expected, records, lr_values, Some((b_cols, &mut values)), |r| if r.skip_flag { 1 } else { u8::from(r.empty) << 1 })?;
            clamp_skip_grid_ones(backend, &mut lr.values);
            Some(lr)
        } else {
            for_each_skip_record(rows, cols, expected, records, |bounds, r| write_cdef_skip_record(b_cols, bounds, r.skip_flag, &mut values))?;
            finalize_cdef_skip_mask(backend, &mut values);
            None
        };
        Ok((crate::filters::cdef::CdefSkipGrid::from_8x8(rows, cols, values).map_err(|_| ReconError::InvalidBounds { context: "CDEF skip grid dimensions" })?, lr))
    };
    pub fn derive_wienerns_lr_tx_skip_grid_reusing(rows: usize, cols: usize, records: &[WienerNsLrTxSkipTransformRecord], values: Vec<u8>) -> ReconResult<WienerNsLrTxSkipGrid> => {
        let expected = rows.checked_mul(cols).filter(|&n| n > 0).ok_or(ReconError::InvalidBounds { context: "LrTxSkip grid dimensions" })?;
        write_tx_skip_grid(rows, cols, expected, records, values, None, |r| u8::from(r.skip_flag || r.empty))
    };
}

def_fns! {
    fn reserve_skip_grid(values: &mut Vec<u8>, expected: usize, fill: u8, context: &'static str) -> ReconResult<()> => {
        values.clear();
        values.try_reserve(expected).map_err(|_| ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context })?;
        values.resize(expected, fill);
        Ok(())
    };
    fn for_each_skip_record(rows: usize, cols: usize, expected: usize, records: &[WienerNsLrTxSkipTransformRecord], mut write: impl FnMut((usize, usize, usize, usize), WienerNsLrTxSkipTransformRecord) -> ReconResult<usize>) -> ReconResult<()> => {
        let mut populated = 0usize;
        for &record in records {
            if record.rows == 0 || record.cols == 0 { return Err(ReconError::InvalidBounds { context: "LrTxSkip transform record dimensions" }); }
            let (row, col) = (usize::from(record.row), usize::from(record.col));
            if row >= rows || col >= cols { return Err(ReconError::InvalidBounds { context: "LrTxSkip transform record bounds" }); }
            populated += write((row, col, row.saturating_add(usize::from(record.rows)).min(rows), col.saturating_add(usize::from(record.cols)).min(cols)), record)?;
        }
        if populated != expected { return Err(ReconError::BufferLengthMismatch { expected, actual: populated }); }
        Ok(())
    };
    fn write_tx_skip_grid(rows: usize, cols: usize, expected: usize, records: &[WienerNsLrTxSkipTransformRecord], mut values: Vec<u8>, mut cdef: Option<(usize, &mut [u8])>, value_of: impl Fn(WienerNsLrTxSkipTransformRecord) -> u8) -> ReconResult<WienerNsLrTxSkipGrid> => {
        reserve_skip_grid(&mut values, expected, WIENERNS_LR_TX_SKIP_UNWRITTEN, "WienerNS LR transform-skip grid")?;
        for_each_skip_record(rows, cols, expected, records, |bounds @ (row, col, r_end, c_end), record| {
            let added = write_wienerns_lr_tx_skip_record(cols, bounds, value_of(record), &mut values)?;
            if !record.skip_flag && let Some(&mut (b_cols, ref mut skipped_8x8)) = cdef.as_mut() {
                let (br0, br1, c0, c1) = (row / 2, (r_end - 1) / 2, col / 2, (c_end - 1) / 2 + 1);
                if br0 == br1 && c1 - c0 == 1 { skipped_8x8[br0 * b_cols + c0] = 0; }
                else { for br in br0..=br1 { skipped_8x8[br * b_cols + c0..br * b_cols + c1].fill(0); } }
            }
            Ok(added)
        })?;
        Ok(WienerNsLrTxSkipGrid { rows, cols, row_offset: 0, values })
    };
    #[inline(always)]
    pub(crate) fn write_cdef_skip_record(b_cols: usize, (row, col, r_end, c_end): (usize, usize, usize, usize), skip_flag: bool, skipped_8x8: &mut [u8]) -> ReconResult<usize> => {
        let (fill, mut added) = (if skip_flag { 0xAAu8 } else { 0x55u8 }, 0usize);
        for br in row / 2..=(r_end - 1) / 2 {
            let r_mask = if br * 2 >= row { 0x0F } else { 0 } | if br * 2 + 1 < r_end { 0xF0 } else { 0 };
            let base = br * b_cols;
            for bc in col / 2..=(c_end - 1) / 2 {
                let c_mask = if bc * 2 >= col { 0x33 } else { 0 } | if bc * 2 + 1 < c_end { 0xCC } else { 0 };
                let (slot, mask) = (&mut skipped_8x8[base + bc], r_mask & c_mask);
                let cur = *slot & mask;
                if cur == 0 { *slot |= fill & mask; added += (mask.count_ones() / 2) as usize; continue; }
                if cur == (fill & mask) { continue; }
                for shift in (0..8).step_by(2).filter(|s| mask & (0b11 << s) != 0) {
                    let bit = 0b11 << shift;
                    if *slot & bit == 0 { *slot |= fill & bit; added += 1; }
                    else if *slot & bit != fill & bit { return Err(ReconError::InvalidBounds { context: "LrTxSkip conflicting transform records" }); }
                }
            }
        }
        Ok(added)
    };
    #[inline(always)]
    pub(crate) fn write_wienerns_lr_tx_skip_record(cols: usize, (row, col, r_end, c_end): (usize, usize, usize, usize), value: u8, values: &mut [u8]) -> ReconResult<usize> => {
        let run = (row * cols + col, cols, r_end - row, c_end - col);
        match run.3 {
            1 => write_tx_skip_rows::<1>(values, run, value), 2 => write_tx_skip_rows::<2>(values, run, value),
            4 => write_tx_skip_rows::<4>(values, run, value), 8 => write_tx_skip_rows::<8>(values, run, value),
            16 => write_tx_skip_rows::<16>(values, run, value), 32 => write_tx_skip_rows::<32>(values, run, value),
            64 => write_tx_skip_rows::<64>(values, run, value), _ => write_tx_skip_rows::<0>(values, run, value),
        }
    };
    #[inline(always)]
    fn write_tx_skip_rows[const N: usize](values: &mut [u8], (start, cols, count, width): (usize, usize, usize, usize), value: u8) -> ReconResult<usize> => {
        let (actual, mut added) = (values.len(), 0usize);
        for row in 0..count {
            let at = start + row * cols;
            let slots = values.get_mut(at..at + if N == 0 { width } else { N }).ok_or(ReconError::BufferLengthMismatch { expected: at.max(actual).saturating_add(1), actual })?;
            if N != 0 && slots == [WIENERNS_LR_TX_SKIP_UNWRITTEN; N] { slots.copy_from_slice(&[value; N]); added += N; continue; }
            for slot in slots {
                if *slot == WIENERNS_LR_TX_SKIP_UNWRITTEN { *slot = value; added += 1; }
                else if *slot != value { return Err(ReconError::InvalidBounds { context: "LrTxSkip conflicting transform records" }); }
            }
        }
        Ok(added)
    };
    pub fn wienerns_lr_source_block_bounds(block: &crate::bitstream::tile_payload::WienerNsLrSourceBlock, subsampling_x: u8, subsampling_y: u8) -> LoopRestorationSourceBounds => LoopRestorationSourceBounds {
        luma_start_x: block.luma_start_x.into(), luma_end_x: block.luma_end_x.into(), luma_start_y: block.luma_start_y.into(), luma_end_y: block.luma_end_y.into(),
        luma_stripe_start_y: block.luma_stripe_start_y.into(), luma_stripe_end_y: block.luma_stripe_end_y.into(), subsampling_x, subsampling_y,
    };
}
