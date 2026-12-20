// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One tile row's ordered commit into the frame.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameSurface, CurrentFrameWorkspace, ReconSample};

use super::super::find_mv_stack::TemporalMotionBlock;
use super::deferred_recon;
use super::tile::{EntryState, LeafSlot, ReconRow, ReconSuperblock};
use crate::Result;
use crate::bitstream::tile_payload::TileBlockDecodedState;

inter_fns! {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn replay_recon_row[T: ReconSample](
        backend: SimdBackend, row: &mut ReconRow, sync_superblocks: &[ReconSuperblock], temporal: &mut Vec<TemporalMotionBlock>,
        expected_ordinal: &mut usize, decoded_any: &mut bool, motion_owed: bool,
        scratch: &mut deferred_recon::InterReconScratch<T>, workspace: Option<&mut CurrentFrameWorkspace<T>>,
        block_decoded: &mut TileBlockDecodedState, shared: &deferred_recon::ReconShared<'_, T>,
    ) -> Result<()> => {
        if row.ordinal != *expected_ordinal { return Err(super::tile::invalid_inter_tile_scheduling_state()); }
        *expected_ordinal = expected_ordinal.saturating_add(1);
        let mut precompute_error = row.take_precompute_error();
        let ReconRow { superblock, residual_coeffs, entries, slots, residual_blocks, residual_planes, .. } = row;
        let superblocks = if sync_superblocks.is_empty() { superblock.as_slice() } else { sync_superblocks };
        if !superblocks.is_empty() {
            let workspace = workspace.ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            scratch.general_intra_mut().residual.quantizer.install_snapshot(shared.quantizer);
            for sb in superblocks {
                let sb_entries = entries.get(sb.entries.clone()).ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
                let last_reader = sb_entries.iter().rposition(|e| {
                    matches!(e.state, EntryState::Intra(_)) || matches!(e.slot(slots), Some(LeafSlot::Inter(cmd)) if cmd.block.reads_current_frame())
                });
                if last_reader.is_some() { let [r, c] = sb.origin; block_decoded.clear_superblock(r, c); }
                for (offset, entry) in sb_entries.iter().enumerate() {
                    if precompute_error.as_ref().is_some_and(|(i, _)| *i == sb.entries.start + offset)
                        && let Some((_, err)) = precompute_error.take()
                    { return Err(err); }
                    if motion_owed && let Some(clear) = entry.temporal_clear_record(sb.origin) { temporal.push(clear); }
                    match (&entry.state, entry.slot(slots)) {
                        (EntryState::Intra(cmd), _) => cmd.reconstruct(backend, residual_planes, residual_coeffs, scratch.general_intra_mut(), workspace, block_decoded, shared.tile_offset),
                        (EntryState::Intrabc(_), Some(LeafSlot::Intrabc(cmd))) => {
                            let (mc, res) = scratch.intrabc_mut();
                            cmd.reconstruct(backend, residual_blocks, residual_coeffs, workspace, mc, res)
                        }
                        (EntryState::Inter(_, placement), Some(LeafSlot::Inter(resolved))) => {
                            let cmd = deferred_recon::InterReconCommand::from_resolved(resolved, *placement, entry.publication.tree_block(sb.origin));
                            scratch.reconstruct(backend, &cmd, &mut CurrentFrameSurface::Frame(workspace), block_decoded, motion_owed.then_some(&mut *temporal), residual_blocks, residual_coeffs, shared)
                        }
                        (EntryState::OutOfFrame | EntryState::Spent, _) => Ok(()),
                        _ => Err(super::invalid_inter_tile_scheduling_state()),
                    }?;
                    if offset < last_reader.unwrap_or(0) { entry.publication.publish_block_decoded(block_decoded); }
                }
            }
        }
        if let Some((_, err)) = precompute_error { return Err(err); }
        *decoded_any |= superblock.take().is_some() || !sync_superblocks.is_empty();
        residual_planes.clear(); entries.clear(); slots.clear(); residual_blocks.clear(); residual_coeffs.clear();
        Ok(())
    };
}
