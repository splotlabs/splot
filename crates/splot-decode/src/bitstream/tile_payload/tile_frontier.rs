// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameHeaderCore, FrameRestorationType, LrParams};
use splot_core::headers::sequence::{SequenceHeader, SequencePartitionConfig, SuperblockSize};
use splot_core::symbol::{SymbolDecoder, SymbolDecoderState};

use super::DecodeTileWorkUnit;
use super::mi_size_state::{TileMiSizeState, TileMiSizeStateError};
use super::partition_allowed::PartitionFeatureFlags;
use super::partition_traversal::{
    DecodedLeafPublication, GeneralIntraPartitionTreeCursor, GeneralIntraPartitionTreeOutput,
    GeneralIntraTreeWalkError, LeafDecoder, TilePartitionFrameFacts,
    TilePartitionLoopRestorationFrameState, TilePartitionLoopRestorationPlaneTool,
    TilePartitionLoopRestorationState, TilePartitionTraversalError, TileTraversalStorage,
};
use crate::DecodeLimits;

const BLOCK_64X64_INDEX: usize = 12;
const BLOCK_128X128_INDEX: usize = 15;
const BLOCK_256X256_INDEX: usize = 18;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TilePartitionFrontierError {
    #[error("partition frontier missing fact: {fact}")]
    MissingFact { fact: &'static str },
    #[error("partition traversal failed: {0}")]
    Traversal(#[from] TilePartitionTraversalError),
    #[error("MI-size state failed: {0}")]
    MiSizeState(#[from] TileMiSizeStateError),
    #[error("partition frontier mismatch: {reason}")]
    UnexpectedFrontier { reason: &'static str },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GeneralIntraMultiblockError<E> {
    #[error("general intra multi-block setup failed: {0}")]
    Setup(#[from] TilePartitionFrontierError),
    #[error("general intra multi-block tree walk failed: {0}")]
    Walk(GeneralIntraTreeWalkError<E>),
}

pub(crate) struct GeneralIntraMultiblockCursor<S> {
    tree: GeneralIntraPartitionTreeCursor<S>,
    mi_size_state: TileMiSizeState,
}

impl GeneralIntraMultiblockCursor<SymbolDecoderState> {
    pub(crate) fn resume(
        self,
        tile_bytes: &[u8],
    ) -> Result<GeneralIntraMultiblockCursor<SymbolDecoder<'_>>, TilePartitionFrontierError> {
        Ok(GeneralIntraMultiblockCursor {
            tree: self.tree.resume(tile_bytes)?,
            mi_size_state: self.mi_size_state,
        })
    }
}

impl<'payload> GeneralIntraMultiblockCursor<SymbolDecoder<'payload>> {
    pub(crate) fn is_exhausted(&self) -> bool {
        self.tree.is_exhausted()
    }

    pub(crate) fn suspend(self) -> GeneralIntraMultiblockCursor<SymbolDecoderState> {
        GeneralIntraMultiblockCursor {
            tree: self.tree.suspend(),
            mi_size_state: self.mi_size_state,
        }
    }
    pub(crate) fn new(
        work_unit: &DecodeTileWorkUnit,
        tile_bytes: &'payload [u8],
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        limits: DecodeLimits,
        lr_records: TileTraversalStorage,
    ) -> Result<Self, TilePartitionFrontierError> {
        let frame = minimal_partition_frame_facts(sequence, core)?;
        let (mi_rows, mi_cols) = frame_mi_dimensions(core)?;
        let tile_rows = work_unit.mi_row_range().start as usize
            ..(work_unit.mi_row_range().end as usize).min(mi_rows);
        let tile_cols = work_unit.mi_col_range().start as usize
            ..(work_unit.mi_col_range().end as usize).min(mi_cols);
        let mi_size_state =
            TileMiSizeState::new_for_tile(tile_rows.clone(), tile_cols.clone(), frame.sb_size())?;
        let tree = GeneralIntraPartitionTreeCursor::new_with_bytes(
            work_unit, tile_bytes, frame, limits, lr_records,
        )?;
        Ok(Self {
            tree,
            mi_size_state,
        })
    }

    pub(crate) fn decode_next_superblock<L, P>(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        on_leaf: &mut L,
        on_published: &mut P,
    ) -> Result<Option<[usize; 2]>, GeneralIntraMultiblockError<L::Error>>
    where
        L: LeafDecoder<'payload>,
        P: FnMut(DecodedLeafPublication, L::Command),
    {
        self.tree
            .decode_next_superblock_with_publication(
                work_unit,
                &mut self.mi_size_state,
                on_leaf,
                on_published,
            )
            .map_err(GeneralIntraMultiblockError::Walk)
    }

    pub(crate) const fn sb_mask(&self) -> usize {
        self.tree.sb_mask()
    }

    /// The § 5.20.2.1 `bru_mode` of the last superblock decoded.
    pub(crate) const fn bru_mode(&self) -> u8 {
        self.tree.bru_mode()
    }

    /// The § 5.20.3.1 `AllowExtraIBCRange` of the last superblock decoded.
    pub(crate) const fn allow_extra_ibc_range(&self) -> bool {
        self.tree.allow_extra_ibc_range()
    }

    /// Whether the next superblock starts a new superblock row.
    pub(crate) const fn at_row_start(&self) -> bool {
        self.tree.at_row_start()
    }

    /// Whether a neighbour grid touched a row its window had already reused.
    pub(crate) fn window_violated(&self) -> bool {
        self.tree.window_violated()
    }

    pub(crate) fn into_output(self) -> GeneralIntraPartitionTreeOutput<'payload> {
        self.tree.into_output()
    }
}

pub(crate) fn minimal_partition_frame_facts(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
) -> Result<TilePartitionFrameFacts, TilePartitionFrontierError> {
    let partition = sequence
        .partition
        .ok_or(TilePartitionFrontierError::MissingFact {
            fact: "sequence.partition",
        })?;
    let frame_is_intra = core
        .frame_is_intra
        .ok_or(TilePartitionFrontierError::MissingFact {
            fact: "frame_is_intra",
        })?;
    let (mi_rows, mi_cols) = frame_mi_dimensions(core)?;
    let chroma = sequence.general.chroma_format_idc;
    let num_planes = if chroma.is_monochrome() { 1 } else { 3 };
    let (subsampling_x, subsampling_y) = chroma.subsampling();
    let filter = sequence
        .filter
        .ok_or(TilePartitionFrontierError::MissingFact {
            fact: "sequence.filter",
        })?;
    let lr_params = core
        .lr_params
        .as_ref()
        .ok_or(TilePartitionFrontierError::MissingFact { fact: "lr_params" })?;
    let loop_restoration = loop_restoration_state(lr_params, num_planes);

    let sb_size_index = frame_sb_size_index(partition.seq_sb_size(), frame_is_intra);

    Ok(TilePartitionFrameFacts::new(
        mi_rows,
        mi_cols,
        sb_size_index,
        num_planes,
        subsampling_x,
        subsampling_y,
        frame_is_intra,
        partition.enable_sdp,
        partition.enable_extended_sdp,
        filter.disable_loopfilters_across_tiles,
        loop_restoration,
        PartitionFeatureFlags::new(
            partition.enable_ext_partitions,
            partition.enable_uneven_4way_partitions,
        ),
        partition.max_pb_aspect_ratio as usize,
    )?)
}

/// Partition frame facts for an all-`BRU_INACTIVE` `OBU_BRIDGE_FRAME`
/// (AV2 § 5.18.2, § 5.20.2.1, § 5.20.3.1).
#[cold]
#[inline(never)]
pub(crate) fn bridge_partition_frame_facts(
    partition: SequencePartitionConfig,
    frame_is_intra: bool,
    mi_rows: usize,
    mi_cols: usize,
    num_planes: usize,
    subsampling_x: bool,
    subsampling_y: bool,
) -> Result<TilePartitionFrameFacts, TilePartitionTraversalError> {
    TilePartitionFrameFacts::new(
        mi_rows,
        mi_cols,
        frame_sb_size_index(partition.seq_sb_size(), frame_is_intra),
        num_planes,
        subsampling_x,
        subsampling_y,
        frame_is_intra,
        partition.enable_sdp,
        partition.enable_extended_sdp,
        false,
        TilePartitionLoopRestorationState::NoSyntax,
        PartitionFeatureFlags::new(
            partition.enable_ext_partitions,
            partition.enable_uneven_4way_partitions,
        ),
        partition.max_pb_aspect_ratio as usize,
    )
}

fn loop_restoration_state(lr: &LrParams, num_planes: usize) -> TilePartitionLoopRestorationState {
    if !lr.uses_lr {
        return TilePartitionLoopRestorationState::NoSyntax;
    }
    let mut plane_tool = [TilePartitionLoopRestorationPlaneTool::None; 3];
    let mut frame_filters_on = [false; 3];
    let mut unit_size = [0usize; 3];
    for plane in 0..num_planes.min(3) {
        let Some(params) = lr.planes.get(plane) else {
            return TilePartitionLoopRestorationState::UnsupportedReadLrSyntax;
        };
        match params.restoration_type {
            FrameRestorationType::None => {}
            FrameRestorationType::WienerNonsep => {
                plane_tool[plane] = TilePartitionLoopRestorationPlaneTool::WienerNs;
                frame_filters_on[plane] = params.frame_filters_on;
                unit_size[plane] = lr.loop_restoration_size[plane] as usize;
            }
            FrameRestorationType::PcWiener if plane == 0 => {
                plane_tool[plane] = TilePartitionLoopRestorationPlaneTool::PcWiener;
                unit_size[plane] = lr.loop_restoration_size[plane] as usize;
            }
            FrameRestorationType::Switchable if plane == 0 => {
                plane_tool[plane] = TilePartitionLoopRestorationPlaneTool::Switchable;
                frame_filters_on[plane] = params.frame_filters_on;
                unit_size[plane] = lr.loop_restoration_size[plane] as usize;
            }
            FrameRestorationType::PcWiener | FrameRestorationType::Switchable => {
                return TilePartitionLoopRestorationState::UnsupportedReadLrSyntax;
            }
        }
    }
    if plane_tool
        .iter()
        .any(|tool| *tool != TilePartitionLoopRestorationPlaneTool::None)
    {
        TilePartitionLoopRestorationState::Frame(TilePartitionLoopRestorationFrameState::new(
            plane_tool,
            frame_filters_on,
            unit_size,
        ))
    } else {
        TilePartitionLoopRestorationState::UnsupportedReadLrSyntax
    }
}

pub(crate) fn frame_mi_dimensions(
    core: &FrameHeaderCore,
) -> Result<(usize, usize), TilePartitionFrontierError> {
    let tile_info = core
        .tile_info
        .as_ref()
        .ok_or(TilePartitionFrontierError::MissingFact { fact: "tile_info" })?;
    let mi_rows =
        *tile_info
            .mi_row_starts
            .last()
            .ok_or(TilePartitionFrontierError::MissingFact {
                fact: "mi_row_starts",
            })? as usize;
    let mi_cols =
        *tile_info
            .mi_col_starts
            .last()
            .ok_or(TilePartitionFrontierError::MissingFact {
                fact: "mi_col_starts",
            })? as usize;
    if mi_rows == 0 || mi_cols == 0 {
        return Err(TilePartitionFrontierError::UnexpectedFrontier {
            reason: "empty_mi_dimensions",
        });
    }
    Ok((mi_rows, mi_cols))
}

fn frame_sb_size_index(seq_sb_size: SuperblockSize, frame_is_intra: bool) -> usize {
    match (seq_sb_size, frame_is_intra) {
        (SuperblockSize::Block256x256, true) | (SuperblockSize::Block128x128, _) => {
            BLOCK_128X128_INDEX
        }
        (SuperblockSize::Block256x256, false) => BLOCK_256X256_INDEX,
        (SuperblockSize::Block64x64, _) => BLOCK_64X64_INDEX,
    }
}

#[cfg(test)]
#[path = "tile_frontier_tests.rs"]
mod tests;
