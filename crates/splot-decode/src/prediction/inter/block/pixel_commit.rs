// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One tile row's ordered commit into the frame.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameSurface, CurrentFrameWorkspace, ReconSample};

use super::deferred_recon;
use super::tile::{EntryState, LeafSlot, ReconRow};
use crate::Result;
use crate::bitstream::tile_payload::TileBlockDecodedState;

inter_fns! {
    /// With `SPANS`, each inter entry whose motion is owed notes the `[entry, start, end]` of its records in `row.temporal_spans`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn replay_recon_row[T: ReconSample, const INTRA_INSTALLED: bool, const SPANS: bool](
        backend: SimdBackend, row: &mut ReconRow, expected_ordinal: &mut usize, decoded_any: &mut bool,
        motion_owed: impl Fn(usize) -> bool, scratch: &mut deferred_recon::InterReconScratch<T>,
        mut workspace: Option<&mut CurrentFrameWorkspace<T>>, block_decoded: &mut TileBlockDecodedState,
        shared: &deferred_recon::ReconShared<'_, T>,
    ) -> Result<()> => {
        if row.ordinal != *expected_ordinal { return Err(super::tile::invalid_inter_tile_scheduling_state()); }
        let mut has_intra = false;
        let result = (|| {
            *expected_ordinal = expected_ordinal.saturating_add(1);
            let mut precompute_error = row.take_precompute_error();
            let ReconRow { superblocks, residual_coeffs, entries, slots, residual_blocks, temporal, temporal_spans, residual_planes, .. } = row;
            if !superblocks.is_empty() {
                let workspace = workspace.as_deref_mut().ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
                for superblock in superblocks.iter() {
                    let sb_entries = entries.get(superblock.entries.clone()).ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
                    let last_reader = sb_entries.iter().rposition(|e| {
                        matches!(e.state, EntryState::Intra(_)) || matches!(e.slot(slots), Some(LeafSlot::Inter(cmd)) if cmd.block.reads_current_frame())
                    });
                    if last_reader.is_some() { let [r, c] = superblock.origin; block_decoded.clear_superblock(r, c); }
                    for (offset, entry) in sb_entries.iter().enumerate() {
                        let motion_owed = motion_owed(superblock.entries.start + offset);
                        if precompute_error.as_ref().is_some_and(|(i, _)| *i == superblock.entries.start + offset)
                            && let Some((_, err)) = precompute_error.take()
                        { return Err(err); }
                        if motion_owed
                            && let Some(clear) = entry.temporal_clear_record(superblock.origin)
                        { temporal.push(clear); }
                        match (&entry.state, entry.slot(slots)) {
                            (EntryState::Intra(cmd), _) => {
                                if !INTRA_INSTALLED && !has_intra {
                                    crate::pipeline::general_intra::swap_general_intra_scratch(scratch.general_intra_mut(), workspace);
                                    has_intra = true;
                                }
                                cmd.reconstruct(backend, residual_planes, residual_coeffs, scratch.general_intra_mut(), workspace, block_decoded, shared.tile_offset)
                            }
                            (EntryState::Intrabc(_), Some(LeafSlot::Intrabc(cmd))) => cmd.reconstruct(backend, residual_blocks, residual_coeffs, workspace),
                            (EntryState::Inter(_, placement), Some(LeafSlot::Inter(resolved))) => {
                                let cmd = deferred_recon::InterReconCommand::from_resolved(resolved, *placement, entry.publication.tree_block(superblock.origin));
                                let start = temporal.len();
                                let done = scratch.reconstruct(backend, &cmd, &mut CurrentFrameSurface::Frame(workspace), block_decoded, motion_owed.then_some(&mut *temporal), residual_blocks, residual_coeffs, shared);
                                if SPANS && motion_owed { temporal_spans.push([superblock.entries.start + offset, start, temporal.len()]); }
                                done
                            }
                            (EntryState::OutOfFrame | EntryState::Spent, _) => Ok(()),
                            _ => Err(super::invalid_inter_tile_scheduling_state()),
                        }?;
                        if offset < last_reader.unwrap_or(0) { entry.publication.publish_block_decoded(block_decoded); }
                    }
                }
            }
            if let Some((_, err)) = precompute_error { return Err(err); }
            *decoded_any |= !superblocks.is_empty();
            residual_planes.clear(); superblocks.clear(); entries.clear(); slots.clear(); residual_blocks.clear(); residual_coeffs.clear();
            Ok(())
        })();
        if !INTRA_INSTALLED && has_intra && let Some(workspace) = workspace {
            crate::pipeline::general_intra::swap_general_intra_scratch(scratch.general_intra_mut(), workspace);
        }
        result
    };
}
