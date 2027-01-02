// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Backward Reference Update (BRU) encoder facade (§ 5.18.2, § 5.20.2.1,
//! § 5.20.5.2, § 7.2).

use std::sync::Arc;

use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::span::ByteOffset;
use splot_core::symbol::Symbol;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

use super::encoder_leaf::EncoderMotion;
use super::{
    EncoderReferences, EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, SharedRecon, rule,
};
use splot_decode::codec_shared::pipeline::{frame_ref_update_from_core, is_key_or_switch};
use splot_decode::codec_shared::prediction::inter::{
    MotionFieldHandle, bru_ref_slot, reference_order_hints, resolve_initial_frame_cdfs,
};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;

/// AV2 § 6.19.2.1 Table 6.21 superblock `bru_mode` values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum BruMode {
    /// `BRU_INACTIVE = 0`: unchanged superblock outside every active region.
    Inactive = 0,
    /// `BRU_SUPPORT = 1`: unchanged superblock on the 1-SB border of an active region.
    Support = 1,
    /// `BRU_ACTIVE = 2`: superblock coded with normal partition and mode syntax.
    Active = 2,
}

impl IntraTileSyntax {
    /// Returns the § 5.18.2 `bru_ref` index when this frame has `use_bru == 1`.
    ///
    /// Per AV2 § 6.19.7.5, active inter blocks must not predict from `bru_ref`
    /// (`RefFrame[0] != bru_ref && RefFrame[1] != bru_ref`).
    #[must_use]
    pub fn bru_ref(&self) -> Option<usize> {
        self.inter
            .as_ref()
            .and_then(|state| state.tile.bru_ref())
            .and_then(|ref_idx| usize::try_from(ref_idx).ok())
    }

    /// Stores the frame's `(modes, sb_cols)` grid on an inter tile for local IntraBC buffer checks.
    pub(crate) fn set_bru_modes(&mut self, modes: Option<(Arc<[BruMode]>, usize)>) {
        if let Some(inter) = self.inter.as_mut() {
            inter.tile.bru_modes = modes;
        }
    }

    /// Writes the § 5.20.2.1 `bru_mode` symbol for a superblock in an active
    /// BRU tile using `TileBruModeCdf`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] on symbol write failure.
    #[cold]
    #[inline(never)]
    pub fn write_bru_mode(&mut self, mode: BruMode, symbols: &mut dyn SymbolSink) -> Result<()> {
        let row = self.tile_row(TileCdfSelector::BruMode)?;
        symbols
            .symbol(row, Symbol::new(mode as u8))
            .map_err(rule("bru_mode"))
    }

    /// Reconstructs, records loop-filter metadata for, and publishes one
    /// § 5.20.5.2 `bru_mode_info()` leaf of a non-active (`BRU_SUPPORT` or
    /// `BRU_INACTIVE`) superblock.
    ///
    /// Resets segment id and segment prediction contexts to 0, resets
    /// `CurrentQIndex` to `base_q_idx`, copies pixels from `bru_ref` with a
    /// zero motion vector (`EIGHTTAP_SHARP`), clears skip coefficient contexts,
    /// records leaf motion in the neighbour grid without updating `RefMvBank`,
    /// publishes leaf MI/block-decoded state, records deblocking/LR metadata
    /// at segment 0's `base_q_idx`, and restores the superblock's planned
    /// segment afterwards.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] on an intra frame, a frame without
    /// `use_bru == 1`, or a prediction/publication failure.
    #[cold]
    #[inline(never)]
    pub fn code_bru_leaf(
        &mut self,
        leaf: &LeafBlock,
        filters: Option<&mut super::FilterRecorder>,
    ) -> Result<()> {
        self.clear_inter_plan();
        self.record_bru_segment(leaf);
        self.enter_bru_block();
        let state = self.inter.as_mut().ok_or(EncoderSyntaxError::Unsupported(
            "bru_mode_info in intra frame",
        ))?;
        let ref_frame = state.tile.bru_ref().ok_or(EncoderSyntaxError::Unsupported(
            "bru_mode_info without use_bru",
        ))?;
        let motion = EncoderMotion::Bru { ref_frame };
        if self.skip_pixel_recon {
            state
                .tile
                .resolve_mvs(&leaf.frontier, motion)
                .map_err(rule("BRU leaf prediction"))?;
        } else {
            state
                .tile
                .predict(
                    &leaf.frontier,
                    motion,
                    &mut self.samples,
                    (&self.recon.block_decoded, self.tools.enable_ibp),
                )
                .map_err(rule("BRU leaf prediction"))?;
        }
        state
            .tile
            .reset_skip_contexts(&leaf.frontier, &mut self.coeff)
            .map_err(rule("BRU skip contexts"))?;
        state
            .tile
            .publish(&leaf.frontier, motion, true, &mut self.samples)
            .map_err(rule("BRU leaf publish"))?;
        self.publish_non_intra_modes(leaf)?;
        if let Some(filters) = filters {
            filters.record_bru_leaf(self, leaf)?;
        }
        self.end_leaf_segment();
        Ok(())
    }
}

impl EncoderReferences {
    /// Returns the reconstructed frame currently stored in reference `slot`,
    /// if valid.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub(crate) fn reference_slot_frame(&self, slot: u32) -> Option<SharedRecon> {
        let index = self.buffer.frame_index_for_slot(slot).ok()?;
        self.frames
            .get(index)?
            .as_ref()
            .map(|(frame, ..)| frame.share())
    }

    /// Reconstructs a `use_bru == 1, bru_inactive == 1` frame by sharing its
    /// equal-dimension `ref_frame_idx[bru_ref]` reference slot (§ 7.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `core` is not a valid `bru_inactive`
    /// header, the referenced slot is missing, or its coded size differs.
    #[cold]
    #[inline(never)]
    pub(crate) fn reconstruct_bru_inactive(&self, core: &FrameHeaderCore) -> Result<SharedRecon> {
        if !core
            .inter
            .as_ref()
            .is_some_and(|inter| inter.use_bru == Some(true) && inter.bru_inactive == Some(true))
        {
            return Err(EncoderSyntaxError::Unsupported(
                "reconstruct_bru_inactive requires use_bru == 1 and bru_inactive == 1",
            ));
        }
        let frame_size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing frame size"))?;
        let ref_slot = bru_ref_slot(core).ok_or(EncoderSyntaxError::Unsupported(
            "bru_inactive without bru_ref slot",
        ))?;
        let shared = self
            .reference_slot_frame(ref_slot)
            .ok_or(EncoderSyntaxError::Unsupported(
                "missing BRU reference slot",
            ))?;
        let coded = shared.info().coded_luma_size();
        if coded.width() != frame_size.width as usize
            || coded.height() != frame_size.height as usize
        {
            return Err(EncoderSyntaxError::Unsupported(
                "BRU reference size mismatch",
            ));
        }
        Ok(shared)
    }

    /// Updates the § 7.23 reference buffer after a `bru_inactive == 1` frame,
    /// preserving initial CDFs, the zero-MV § 7.2 motion field, and no CCSO
    /// grid — matching the decoder's `decode_bridge_frame` path bit-for-bit.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when header or reference state is invalid.
    #[cold]
    #[inline(never)]
    pub(crate) fn update_bru_inactive(
        &mut self,
        core: &FrameHeaderCore,
        frame: SharedRecon,
        (mlayer, tlayer): (EmbeddedLayerId, TemporalLayerId),
    ) -> Result<()> {
        let frame_size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing frame size"))?;
        let ref_slot = bru_ref_slot(core).ok_or(EncoderSyntaxError::Unsupported(
            "bru_inactive without bru_ref slot",
        ))?;
        let ref_slot_index = usize::try_from(ref_slot)
            .map_err(|_| EncoderSyntaxError::Unsupported("bru_ref slot"))?;
        let search_cache = self.ref_slot_cache(ref_slot).unwrap_or_default();
        let reference_order_hint = self
            .header_view()
            .slot_facts_or_default(ref_slot_index)
            .map(|f| f.order_hint)
            .ok_or(EncoderSyntaxError::Unsupported("bru_ref order hint"))?;
        let current_order_hint = core
            .display_order_hint()
            .ok_or(EncoderSyntaxError::Unsupported("missing order hint"))?;
        let cdfs = resolve_initial_frame_cdfs(
            self.backend,
            core,
            &self.sequence,
            self.metadata(),
            None,
            ByteOffset::new(0),
        )
        .map_err(rule("BRU inactive CDFs"))?;
        let stores_motion = core.refresh_frame_flags.is_some_and(|flags| flags != 0)
            && self.sequence.inter.enable_ref_frame_mvs;
        let motion = if stores_motion {
            let inter = core.inter.as_ref().ok_or(EncoderSyntaxError::Unsupported(
                "bru_inactive without inter header",
            ))?;
            let partition = self.sequence.partition;
            let frame_is_intra = core
                .frame_is_intra
                .ok_or(EncoderSyntaxError::Unsupported("missing frame_is_intra"))?;
            let sb_h4 = splot_decode::codec_shared::tile::frame_superblock_h4(
                partition.seq_sb_size(),
                frame_is_intra,
            );
            let ref_hints = reference_order_hints(&inter.ref_frame_idx, self.header_view());
            let field = splot_decode::codec_shared::prediction::inter::bridge::motion_field(
                frame_size,
                sb_h4,
                current_order_hint,
                reference_order_hint,
                &ref_hints,
            )
            .ok_or(EncoderSyntaxError::Unsupported("BRU inactive motion field"))?;
            Some(MotionFieldHandle::settled(field))
        } else {
            None
        };
        if core.obu_type == ObuType::ClosedLoopKey {
            self.buffer.invalidate_all();
        }
        self.buffer.prepare_for_frame(core.obu_type, true);
        let update = frame_ref_update_from_core(core, &self.sequence, mlayer, tlayer)
            .map_err(rule("reference update"))?;
        let index = (0..=self.frames.len())
            .find(|&index| !self.buffer.retains(index))
            .unwrap_or(self.frames.len());
        if index == self.frames.len() {
            self.frames.push(None);
        }
        self.frames[index] = Some((
            frame,
            cdfs,
            motion,
            Arc::new(core.clone()),
            None,
            None,
            search_cache,
        ));
        self.buffer.update(index, &update, is_key_or_switch(core));
        self.buffer.note_frame(core.obu_type, true, &update);
        self.settle()
    }
}
