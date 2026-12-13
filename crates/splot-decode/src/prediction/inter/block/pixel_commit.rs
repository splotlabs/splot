// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One tile row's ordered commit into the frame.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameSurface, CurrentFrameWorkspace, ReconSample};

use super::deferred_recon;
use super::temporal::MotionTarget;
use super::tile::{EntryState, LeafSlot, ReconRow};
use crate::Result;
use crate::bitstream::tile_payload::TileBlockDecodedState;

pub(super) enum Commit<'a> {
    Serial(&'a mut super::TemporalMotionField),
    Scheduled { motion_owed: bool },
}

#[expect(clippy::too_many_arguments)]
pub(super) fn replay_recon_row<T: ReconSample>(
    backend: SimdBackend,
    row: &mut ReconRow,
    expected_ordinal: &mut usize,
    decoded_any: &mut bool,
    commit: Commit<'_>,
    scratch: &mut deferred_recon::InterReconScratch<T>,
    mut workspace: Option<&mut CurrentFrameWorkspace<T>>,
    block_decoded: &mut TileBlockDecodedState,
    shared: &deferred_recon::ReconShared<'_, T>,
) -> Result<()> {
    if row.ordinal != *expected_ordinal {
        return Err(super::tile::invalid_inter_tile_scheduling_state());
    }
    let swap_intra = matches!(commit, Commit::Scheduled { .. });
    let mut has_intra = false;
    let result = (|| {
        *expected_ordinal = expected_ordinal.saturating_add(1);
        let mut precompute_error = row.take_precompute_error();
        let ReconRow {
            superblocks,
            residual_coeffs,
            entries,
            slots,
            residual_blocks,
            temporal,
            residual_planes,
            ..
        } = row;
        let mut records = match commit {
            Commit::Serial(field) => Some(MotionTarget::Direct(field)),
            Commit::Scheduled { motion_owed } => {
                motion_owed.then_some(MotionTarget::Buffered(temporal))
            }
        };
        if !superblocks.is_empty() {
            let workspace = workspace
                .as_deref_mut()
                .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            for superblock in superblocks.iter() {
                let superblock_entries = entries
                    .get(superblock.entries.clone())
                    .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
                let last_decoded_reader = superblock_entries.iter().rposition(|entry| {
                    matches!(entry.state, EntryState::Intra(_))
                        || matches!(entry.slot(slots), Some(LeafSlot::Inter(c)) if c.reads_current_frame())
                });
                if last_decoded_reader.is_some() {
                    let [r, c] = superblock.origin;
                    block_decoded.clear_superblock(r, c);
                }
                for (offset, entry) in superblock_entries.iter().enumerate() {
                    if precompute_error
                        .as_ref()
                        .is_some_and(|(index, _)| *index == superblock.entries.start + offset)
                        && let Some((_, error)) = precompute_error.take()
                    {
                        return Err(error);
                    }
                    if let Some(records) = &mut records
                        && let Some(clear) = entry.temporal_clear_record(
                            superblock.origin,
                            slots,
                            shared.mi_rows,
                            shared.mi_cols,
                            shared.current_order_hint,
                        )
                    {
                        records.push(clear);
                    }
                    match (&entry.state, entry.slot(slots)) {
                        (EntryState::Intra(command), _) => {
                            if swap_intra && !has_intra {
                                crate::pipeline::general_intra::swap_general_intra_scratch(
                                    scratch.general_intra_mut(),
                                    workspace,
                                );
                                has_intra = true;
                            }
                            command.reconstruct(
                                backend,
                                residual_planes,
                                residual_coeffs,
                                scratch.general_intra_mut(),
                                workspace,
                                block_decoded,
                                shared.tile_offset,
                            )
                        }
                        (_, Some(LeafSlot::Intrabc(command))) => command.reconstruct(
                            backend,
                            residual_blocks,
                            residual_coeffs,
                            workspace,
                        ),
                        (_, Some(LeafSlot::Inter(command))) => scratch.reconstruct(
                            backend,
                            command,
                            &mut CurrentFrameSurface::Frame(workspace),
                            block_decoded,
                            records.as_mut(),
                            residual_blocks,
                            residual_coeffs,
                            shared,
                        ),
                        _ => Ok(()),
                    }?;
                    if offset < last_decoded_reader.unwrap_or(0) {
                        entry.publication.publish_block_decoded(block_decoded);
                    }
                }
            }
        }
        if let Some((_, error)) = precompute_error {
            return Err(error);
        }
        *decoded_any |= !superblocks.is_empty();
        residual_planes.clear();
        superblocks.clear();
        entries.clear();
        slots.clear();
        residual_blocks.clear();
        residual_coeffs.clear();
        Ok(())
    })();
    if swap_intra
        && has_intra
        && let Some(workspace) = workspace
    {
        crate::pipeline::general_intra::swap_general_intra_scratch(
            scratch.general_intra_mut(),
            workspace,
        );
    }
    result
}
