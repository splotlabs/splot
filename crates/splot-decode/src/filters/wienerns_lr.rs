// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_recon::{LoopRestorationSourceBounds, ReconError, Result as ReconResult};

use crate::error::{DecodeError, Result};

const WIENERNS_LR_TX_SKIP_UNWRITTEN: u8 = u8::MAX;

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

#[derive(Clone, Copy)]
pub struct FilterRecordNeeds {
    pub(crate) deblock: bool,
    pub(crate) tx_skip: bool,
}

impl FilterRecordNeeds {
    pub const ALL: Self = Self {
        deblock: true,
        tx_skip: true,
    };

    pub(crate) fn from_frame(core: &splot_core::headers::frame::FrameHeaderCore) -> Self {
        Self {
            deblock: core
                .deblocking_filter_params
                .as_ref()
                .is_some_and(|f| f.apply_deblocking_filter != [false; 4])
                || core
                    .lossless_info
                    .as_ref()
                    .is_some_and(|i| i.has_lossless_segment),
            tx_skip: core
                .cdef_params
                .as_ref()
                .is_some_and(|c| c.cdef_on_skip_txfm_frame_enable == Some(false))
                || lr_uses_tx_skip(core),
        }
    }

    pub(crate) const fn any(self) -> bool {
        self.deblock || self.tx_skip
    }

    pub(crate) fn record_luma(
        self,
        blocks: &mut Vec<crate::filters::deblock::DeblockBlock>,
        skips: &mut Vec<WienerNsLrTxSkipTransformRecord>,
        block: crate::filters::deblock::DeblockBlock,
        eob: usize,
    ) {
        if self.tx_skip {
            skips.push(WienerNsLrTxSkipTransformRecord::from_luma(&block, eob));
        }
        if self.deblock {
            blocks.push(block);
        }
    }
}

impl Default for FilterRecordNeeds {
    fn default() -> Self {
        Self::ALL
    }
}

fn lr_uses_tx_skip(core: &splot_core::headers::frame::FrameHeaderCore) -> bool {
    use splot_core::headers::frame::FrameRestorationType as Frt;
    core.lr_params
        .as_ref()
        .and_then(|lr| lr.planes.first())
        .is_some_and(|p| {
            matches!(p.restoration_type, Frt::PcWiener | Frt::Switchable)
                || (p.restoration_type == Frt::WienerNonsep
                    && p.frame_filters_on
                    && p.num_filter_classes.unwrap_or(1) > 1)
        })
}

#[derive(Clone, Copy)]
pub(crate) struct DirectDeblockFacts {
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) luma_active: bool,
    pub(crate) chroma_sub: Option<(usize, usize)>,
}

#[derive(Default)]
pub struct FrameFilterRecords {
    pub deblock_blocks: Vec<crate::filters::deblock::DeblockBlock>,
    pub chroma_deblock_blocks: crate::filters::deblock::ChromaDeblockRecords,
    /// Whether any luma / chroma deblock block carries `sub_pu_size.is_some()`.
    pub has_deblock_sub_pu: [bool; 2],
    pub(crate) direct_deblock_facts: Option<DirectDeblockFacts>,
    pub tx_skip_records: Vec<WienerNsLrTxSkipTransformRecord>,
    pub lr_source_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
    pub lr_unit_filters: Vec<crate::bitstream::tile_payload::WienerNsLrUnitFilter>,
    pub(crate) stripes: FilterStripeLists,
    pub(crate) deblock_grids: crate::filters::deblock::DeblockGridStorage,
    pub(crate) buffers: Option<std::sync::Arc<crate::support::decode_buffers::DecodeBuffers>>,
    pub cdef_grid_values: Vec<u8>,
    pub(crate) gdf_grid_values: Vec<u8>,
    pub(crate) cdef_strengths: Vec<crate::filters::cdef::CdefFrameParams>,
    pub tx_skip_grid_values: Vec<u8>,
    pub cdef_skip_grid_values: Vec<u8>,
    pub lossless_cells: [Vec<bool>; 2],
    /// Spent stripe input windows, for the next filter phase to fill.
    pub filter_windows: Vec<splot_recon::RetiredFramePlanes>,
    /// The frame's `BruModes`, `None` when `use_bru == 0`.
    pub bru_modes: Option<std::sync::Arc<crate::filters::bru::BruModeMap>>,
}

#[derive(Default)]
pub(crate) struct FilterStripeLists {
    pub(crate) ranges: Vec<(usize, usize)>,
    pub(crate) lifecycles: Vec<recon::StripeLifecycle>,
}

impl FrameFilterRecords {
    pub(crate) fn clear(&mut self) {
        self.deblock_blocks.clear();
        self.chroma_deblock_blocks.clear();
        self.has_deblock_sub_pu = [false; 2];
        self.direct_deblock_facts = None;
        self.tx_skip_records.clear();
        self.lr_source_blocks.clear();
        self.lr_unit_filters.clear();
    }

    pub(crate) fn arm_direct_deblock_facts(
        &mut self,
        mi_rows: usize,
        mi_cols: usize,
        filter: splot_core::headers::frame::DeblockingFilterParams,
        chroma: splot_core::headers::sequence::ChromaFormatIdc,
    ) -> Result<()> {
        let luma_active = filter.apply_deblocking_filter[0] || filter.apply_deblocking_filter[1];
        let chroma_sub = (chroma != splot_core::headers::sequence::ChromaFormatIdc::Monochrome
            && filter.apply_deblocking_filter[2..] != [false; 2])
            .then(|| {
                let (sx, sy) = chroma.subsampling();
                (usize::from(sx), usize::from(sy))
            });
        if !self.deblock_grids.has_storage()
            && let Some(pool) = &self.buffers
        {
            self.deblock_grids = pool.take_deblock_grids();
        }
        self.deblock_grids
            .init_direct_facts(mi_rows, mi_cols, luma_active, chroma_sub)
            .map_err(|err| match err {
                crate::filters::deblock::DeblockError::Allocation { plane, context } => {
                    DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed {
                        plane,
                        context,
                    })
                }
                _ => DecodeError::from(
                    crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState,
                ),
            })?;
        self.direct_deblock_facts = Some(DirectDeblockFacts {
            mi_rows,
            mi_cols,
            luma_active,
            chroma_sub,
        });
        Ok(())
    }
}

pub(crate) fn selectable_symbol_read_error(
    offset: ByteOffset,
    spec_section: &'static str,
) -> DecodeError {
    crate::pipeline::malformed_tile_payload(
        offset,
        spec_section,
        "selectable transform-record syntax read failed",
    )
}

pub(crate) fn frame_sb_size4(sequence: &SequenceHeader, frame_is_intra: bool) -> Result<usize> {
    let p = sequence
        .partition
        .as_ref()
        .ok_or(crate::error::DecodeHeaderStateError::InvalidSelectableTransformRecords)?;
    Ok(crate::tile::frame_superblock_h4(
        p.seq_sb_size(),
        frame_is_intra,
    ))
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WienerNsLrTxSkipLookup {
    pub(crate) row: usize,
    pub(crate) col: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WienerNsLrTxSkipGrid {
    rows: usize,
    cols: usize,
    values: Vec<u8>,
}

impl WienerNsLrTxSkipGrid {
    pub(crate) fn new(rows: usize, cols: usize, values: Vec<u8>) -> ReconResult<Self> {
        let expected =
            rows.checked_mul(cols)
                .filter(|&n| n > 0)
                .ok_or(ReconError::InvalidBounds {
                    context: "LrTxSkip grid dimensions",
                })?;
        if values.len() != expected {
            return Err(ReconError::BufferLengthMismatch {
                expected,
                actual: values.len(),
            });
        }
        Ok(Self { rows, cols, values })
    }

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

    /// Row `row` from column `col` to its end, checked to hold `len` values.
    #[inline]
    pub fn run(&self, row: usize, col: usize, len: usize) -> ReconResult<&[u8]> {
        col.checked_add(len)
            .filter(|&end| row < self.rows && end <= self.cols)
            .and_then(|_| {
                let start = row.checked_mul(self.cols)?.checked_add(col)?;
                self.values.get(start..start + (self.cols - col))
            })
            .ok_or(ReconError::InvalidBounds {
                context: "LrTxSkip grid lookup",
            })
    }

    pub(crate) fn into_values(self) -> Vec<u8> {
        self.values
    }
}

pub(crate) fn derive_cdef_skip_grid(
    rows: usize,
    cols: usize,
    records: &[WienerNsLrTxSkipTransformRecord],
    values: Vec<u8>,
) -> ReconResult<crate::filters::cdef::CdefSkipGrid> {
    let cells = derive_wienerns_lr_skip_grid(rows, cols, records, values, |r| r.skip_flag)?;
    crate::filters::cdef::CdefSkipGrid::new(rows, cols, cells.into_values()).map_err(|_| {
        ReconError::InvalidBounds {
            context: "CDEF skip grid dimensions",
        }
    })
}

pub fn derive_wienerns_lr_tx_skip_grid_reusing(
    rows: usize,
    cols: usize,
    records: &[WienerNsLrTxSkipTransformRecord],
    values: Vec<u8>,
) -> ReconResult<WienerNsLrTxSkipGrid> {
    derive_wienerns_lr_skip_grid(rows, cols, records, values, |r| r.skip_flag || r.empty)
}

#[cfg(test)]
pub(crate) fn derive_wienerns_lr_tx_skip_grid_retention(
    rows: usize,
    cols: usize,
    records: &[WienerNsLrTxSkipTransformRecord],
) -> ReconResult<WienerNsLrTxSkipGrid> {
    derive_wienerns_lr_tx_skip_grid_reusing(rows, cols, records, Vec::new())
}

fn derive_wienerns_lr_skip_grid(
    rows: usize,
    cols: usize,
    records: &[WienerNsLrTxSkipTransformRecord],
    mut values: Vec<u8>,
    value_of: impl Fn(WienerNsLrTxSkipTransformRecord) -> bool,
) -> ReconResult<WienerNsLrTxSkipGrid> {
    let expected = rows
        .checked_mul(cols)
        .filter(|&n| n > 0)
        .ok_or(ReconError::InvalidBounds {
            context: "LrTxSkip grid dimensions",
        })?;
    values.clear();
    values
        .try_reserve(expected)
        .map_err(|_| ReconError::WorkspaceAllocationFailed {
            plane: splot_recon::PlaneId::Y,
            context: "WienerNS LR transform-skip grid",
        })?;
    values.resize(expected, WIENERNS_LR_TX_SKIP_UNWRITTEN);
    let mut populated = 0usize;
    for &record in records {
        let value = u8::from(value_of(record));
        write_wienerns_lr_tx_skip_record(rows, cols, record, value, &mut values, &mut populated)?;
    }
    if populated != expected {
        return Err(ReconError::BufferLengthMismatch {
            expected,
            actual: populated,
        });
    }
    WienerNsLrTxSkipGrid::new(rows, cols, values)
}

#[expect(clippy::inline_always, reason = "one call per transform record")]
#[inline(always)]
fn write_wienerns_lr_tx_skip_record(
    rows: usize,
    cols: usize,
    record: WienerNsLrTxSkipTransformRecord,
    value: u8,
    values: &mut [u8],
    populated: &mut usize,
) -> ReconResult<()> {
    if record.rows == 0 || record.cols == 0 {
        return Err(ReconError::InvalidBounds {
            context: "LrTxSkip transform record dimensions",
        });
    }
    let (row, col) = (usize::from(record.row), usize::from(record.col));
    if row >= rows || col >= cols {
        return Err(ReconError::InvalidBounds {
            context: "LrTxSkip transform record bounds",
        });
    }
    let start = row * cols + col;
    let width = usize::from(record.cols).min(cols - col);
    let run = (
        start,
        cols,
        (row + usize::from(record.rows)).min(rows) - row,
    );
    match width {
        1 => write_tx_skip_rows::<1>(values, run, value, populated),
        2 => write_tx_skip_rows::<2>(values, run, value, populated),
        4 => write_tx_skip_rows::<4>(values, run, value, populated),
        8 => write_tx_skip_rows::<8>(values, run, value, populated),
        16 => write_tx_skip_rows::<16>(values, run, value, populated),
        32 => write_tx_skip_rows::<32>(values, run, value, populated),
        64 => write_tx_skip_rows::<64>(values, run, value, populated),
        _ => {
            let mut at = start;
            for _ in 0..run.2 {
                let actual = values.len();
                let slots =
                    values
                        .get_mut(at..at + width)
                        .ok_or(ReconError::BufferLengthMismatch {
                            expected: at.max(actual).saturating_add(1),
                            actual,
                        })?;
                write_tx_skip_slots(slots, value, populated)?;
                at += cols;
            }
            Ok(())
        }
    }
}

#[expect(clippy::inline_always, reason = "one fixed-width run per row")]
#[inline(always)]
fn write_tx_skip_rows<const N: usize>(
    values: &mut [u8],
    (start, cols, count): (usize, usize, usize),
    value: u8,
    populated: &mut usize,
) -> ReconResult<()> {
    let mut at = start;
    for _ in 0..count {
        let actual = values.len();
        let slots = values
            .get_mut(at..)
            .and_then(<[u8]>::first_chunk_mut::<N>)
            .ok_or_else(|| ReconError::BufferLengthMismatch {
                expected: at.max(actual).saturating_add(1),
                actual,
            })?;
        if *slots == [WIENERNS_LR_TX_SKIP_UNWRITTEN; N] {
            *slots = [value; N];
            *populated += N;
        } else {
            write_tx_skip_slots(slots, value, populated)?;
        }
        at += cols;
    }
    Ok(())
}

#[expect(clippy::inline_always, reason = "one call per transform record row")]
#[inline(always)]
fn write_tx_skip_slots(slots: &mut [u8], value: u8, populated: &mut usize) -> ReconResult<()> {
    if mi_run_is(slots, WIENERNS_LR_TX_SKIP_UNWRITTEN) {
        crate::support::fill_mi_run(slots, value);
        *populated += slots.len();
        return Ok(());
    }
    for slot in slots {
        if *slot == WIENERNS_LR_TX_SKIP_UNWRITTEN {
            *slot = value;
            *populated += 1;
        } else if *slot != value {
            return Err(ReconError::InvalidBounds {
                context: "LrTxSkip conflicting transform records",
            });
        }
    }
    Ok(())
}

fn mi_run_is(run: &[u8], value: u8) -> bool {
    fn ends<const N: usize>(run: &[u8], value: u8) -> bool {
        run[..N] == [value; N] && run[run.len() - N..] == [value; N]
    }
    match run.len() {
        4..=7 => ends::<4>(run, value),
        8..=15 => ends::<8>(run, value),
        16..=32 => ends::<16>(run, value),
        _ => run.iter().all(|&slot| slot == value),
    }
}

pub fn wienerns_lr_source_block_bounds(
    block: &crate::bitstream::tile_payload::WienerNsLrSourceBlock,
    subsampling_x: u8,
    subsampling_y: u8,
) -> LoopRestorationSourceBounds {
    LoopRestorationSourceBounds {
        luma_start_x: block.luma_start_x,
        luma_end_x: block.luma_end_x,
        luma_start_y: block.luma_start_y,
        luma_end_y: block.luma_end_y,
        luma_stripe_start_y: block.luma_stripe_start_y,
        luma_stripe_end_y: block.luma_stripe_end_y,
        subsampling_x,
        subsampling_y,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mi_run_is_checks_every_slot_of_every_run_length() {
        for len in 0..=40 {
            let mut run = vec![7u8; len];
            assert!(super::mi_run_is(&run, 7), "len {len}");
            for index in 0..len {
                run[index] = 6;
                assert!(!super::mi_run_is(&run, 7), "len {len} index {index}");
                run[index] = 7;
            }
        }
    }
}
