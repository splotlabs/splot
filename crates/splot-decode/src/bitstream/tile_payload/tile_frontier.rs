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
    TilePartitionLoopRestorationFrameState, TilePartitionLoopRestorationPlaneTool as PlaneTool,
    TilePartitionLoopRestorationState as LrState, TilePartitionTraversalError,
    TileTraversalStorage,
};
use crate::DecodeLimits;

const BLOCK_64X64_INDEX: usize = 12;
const BLOCK_128X128_INDEX: usize = 15;
const BLOCK_256X256_INDEX: usize = 18;

type Res<T> = Result<T, TilePartitionFrontierError>;
use TilePartitionFrontierError as E;

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum TilePartitionFrontierError {
        #[error("partition frontier missing fact: {fact}")] MissingFact { fact: &'static str },
        #[error("partition traversal failed: {0}")] Traversal(#[from] TilePartitionTraversalError),
        #[error("MI-size state failed: {0}")] MiSizeState(#[from] TileMiSizeStateError),
        #[error("partition frontier mismatch: {reason}")] UnexpectedFrontier { reason: &'static str },
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GeneralIntraMultiblockError<Err> {
    #[error("general intra multi-block setup failed: {0}")]
    Setup(#[from] TilePartitionFrontierError),
    #[error("general intra multi-block tree walk failed: {0}")]
    Walk(GeneralIntraTreeWalkError<Err>),
}

pub struct GeneralIntraMultiblockCursor<S> {
    tree: GeneralIntraPartitionTreeCursor<S>,
    mi_size_state: TileMiSizeState,
}

impl GeneralIntraMultiblockCursor<SymbolDecoderState> {
    pub(crate) fn resume(
        self,
        tile_bytes: &[u8],
    ) -> Res<GeneralIntraMultiblockCursor<SymbolDecoder<'_>>> {
        Ok(GeneralIntraMultiblockCursor {
            tree: self.tree.resume(tile_bytes)?,
            mi_size_state: self.mi_size_state,
        })
    }
}

impl<'payload> GeneralIntraMultiblockCursor<SymbolDecoder<'payload>> {
    crate_getters! {
        pub(crate) fn is_exhausted(&self) -> bool => self.tree.is_exhausted();
        pub(crate) fn suspend(self) -> GeneralIntraMultiblockCursor<SymbolDecoderState> => GeneralIntraMultiblockCursor { tree: self.tree.suspend(), mi_size_state: self.mi_size_state };
        pub(crate) const fn sb_mask(&self) -> usize => self.tree.sb_mask();
        pub(crate) const fn next_sb_row(&self) -> usize => self.tree.next_sb_row();
        pub(crate) fn drain_lr_records(&mut self, blocks: &mut Vec<super::WienerNsLrSourceBlock>, filters: &mut Vec<super::WienerNsLrUnitFilter>) => self.tree.drain_lr_records(blocks, filters);
        pub(crate) const fn bru_mode(&self) -> u8 => self.tree.bru_mode();
        pub(crate) const fn allow_extra_ibc_range(&self) -> bool => self.tree.allow_extra_ibc_range();
        pub(crate) const fn at_row_start(&self) -> bool => self.tree.at_row_start();
        pub(crate) fn window_violated(&self) -> bool => self.tree.window_violated();
        pub(crate) fn into_output(self) -> GeneralIntraPartitionTreeOutput<'payload> => self.tree.into_output();
    }

    pub(crate) fn new(
        wu: &DecodeTileWorkUnit,
        tile_bytes: &'payload [u8],
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        limits: DecodeLimits,
        lr_records: TileTraversalStorage,
    ) -> Res<Self> {
        let frame = minimal_partition_frame_facts(seq, core)?;
        let rows =
            wu.mi_row_range().start as usize..(wu.mi_row_range().end as usize).min(frame.mi_rows());
        let cols =
            wu.mi_col_range().start as usize..(wu.mi_col_range().end as usize).min(frame.mi_cols());
        let mi_size_state = TileMiSizeState::new_for_tile(rows, cols, frame.sb_size())?;
        let tree = GeneralIntraPartitionTreeCursor::new_with_bytes(
            wu, tile_bytes, frame, limits, lr_records,
        )?;
        Ok(Self {
            tree,
            mi_size_state,
        })
    }

    pub(crate) fn decode_next_superblock<L, P>(
        &mut self,
        wu: &mut DecodeTileWorkUnit,
        on_leaf: &mut L,
        on_published: &mut P,
    ) -> Result<Option<[usize; 2]>, GeneralIntraMultiblockError<L::Error>>
    where
        L: LeafDecoder<'payload>,
        P: FnMut(DecodedLeafPublication, L::Command),
    {
        self.tree
            .decode_next_superblock_with_publication(
                wu,
                &mut self.mi_size_state,
                on_leaf,
                on_published,
            )
            .map_err(GeneralIntraMultiblockError::Walk)
    }
}

pub fn minimal_partition_frame_facts(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
) -> Res<TilePartitionFrameFacts> {
    let part = seq.partition.ok_or(E::MissingFact {
        fact: "sequence.partition",
    })?;
    let is_intra = core.frame_is_intra.ok_or(E::MissingFact {
        fact: "frame_is_intra",
    })?;
    let ti = core
        .tile_info
        .as_ref()
        .ok_or(E::MissingFact { fact: "tile_info" })?;
    let mi_rows = *ti.mi_row_starts.last().ok_or(E::MissingFact {
        fact: "mi_row_starts",
    })? as usize;
    let mi_cols = *ti.mi_col_starts.last().ok_or(E::MissingFact {
        fact: "mi_col_starts",
    })? as usize;
    if mi_rows == 0 || mi_cols == 0 {
        return Err(E::UnexpectedFrontier {
            reason: "empty_mi_dimensions",
        });
    }
    let chroma = seq.general.chroma_format_idc;
    let num_planes = if chroma.is_monochrome() { 1 } else { 3 };
    let (sub_x, sub_y) = chroma.subsampling();
    let filter = seq.filter.ok_or(E::MissingFact {
        fact: "sequence.filter",
    })?;
    let lr = core
        .lr_params
        .as_ref()
        .ok_or(E::MissingFact { fact: "lr_params" })?;
    Ok(TilePartitionFrameFacts::new(
        mi_rows,
        mi_cols,
        frame_sb_size_index(part.frame_sb_size(is_intra)),
        num_planes,
        sub_x,
        sub_y,
        is_intra,
        part.enable_sdp,
        part.enable_extended_sdp,
        filter.disable_loopfilters_across_tiles,
        loop_restoration_state(lr, num_planes),
        PartitionFeatureFlags::new(
            part.enable_ext_partitions,
            part.enable_uneven_4way_partitions,
        ),
        part.max_pb_aspect_ratio as usize,
    )?)
}

/// Partition frame facts for an all-`BRU_INACTIVE` `OBU_BRIDGE_FRAME`.
#[cold]
#[inline(never)]
pub fn bridge_partition_frame_facts(
    part: SequencePartitionConfig,
    is_intra: bool,
    mi_rows: usize,
    mi_cols: usize,
    num_planes: usize,
    sub_x: bool,
    sub_y: bool,
) -> Result<TilePartitionFrameFacts, TilePartitionTraversalError> {
    TilePartitionFrameFacts::new(
        mi_rows,
        mi_cols,
        frame_sb_size_index(part.frame_sb_size(is_intra)),
        num_planes,
        sub_x,
        sub_y,
        is_intra,
        part.enable_sdp,
        part.enable_extended_sdp,
        false,
        LrState::NoSyntax,
        PartitionFeatureFlags::new(
            part.enable_ext_partitions,
            part.enable_uneven_4way_partitions,
        ),
        part.max_pb_aspect_ratio as usize,
    )
}

fn loop_restoration_state(lr: &LrParams, num_planes: usize) -> LrState {
    if !lr.uses_lr {
        return LrState::NoSyntax;
    }
    let (mut tools, mut filters_on, mut sizes) = ([PlaneTool::None; 3], [false; 3], [0usize; 3]);
    for plane in 0..num_planes.min(3) {
        let Some(p) = lr.planes.get(plane) else {
            return LrState::UnsupportedReadLrSyntax;
        };
        let (tool, on) = match p.restoration_type {
            FrameRestorationType::None => continue,
            FrameRestorationType::WienerNonsep => (PlaneTool::WienerNs, p.frame_filters_on),
            FrameRestorationType::PcWiener if plane == 0 => (PlaneTool::PcWiener, false),
            FrameRestorationType::Switchable if plane == 0 => {
                (PlaneTool::Switchable, p.frame_filters_on)
            }
            FrameRestorationType::PcWiener | FrameRestorationType::Switchable => {
                return LrState::UnsupportedReadLrSyntax;
            }
        };
        (tools[plane], filters_on[plane], sizes[plane]) =
            (tool, on, lr.loop_restoration_size[plane] as usize);
    }
    if tools.iter().any(|&t| t != PlaneTool::None) {
        LrState::Frame(TilePartitionLoopRestorationFrameState::new(
            tools, filters_on, sizes,
        ))
    } else {
        LrState::UnsupportedReadLrSyntax
    }
}

crate_getters! {
    const fn frame_sb_size_index(size: SuperblockSize) -> usize => match size {
        SuperblockSize::Block64x64 => BLOCK_64X64_INDEX,
        SuperblockSize::Block128x128 => BLOCK_128X128_INDEX,
        SuperblockSize::Block256x256 => BLOCK_256X256_INDEX,
    };
}

#[cfg(test)]
#[path = "tile_frontier_tests.rs"]
mod tests;
