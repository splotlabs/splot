// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter-frame state of the encoder facade: the decoder's § 7.23 reference
//! buffer over the encoder's reconstructed frames, and the single-reference,
//! compound and skip-mode inter leaves of § 5.20.7.
//!
//! An inter leaf is planned with [`IntraTileSyntax::plan_inter_leaf`], which
//! runs the decoder's § 7.12 stack and § 7.11.3 motion compensation into the
//! frame. The encoder codes the residual of the planned transform blocks, adds
//! it with [`IntraTileSyntax::reconstruct_inter`], writes the leaf syntax, and
//! publishes the leaf; publication runs the decoder's § 7.12 resolution and
//! fails when it derives other motion vectors than the plan.

use std::sync::Arc;

use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::{FrameHeaderCore, FrameType, ReferenceHeaderState};
use splot_core::headers::sequence::{CroppingWindow, SequenceHeader};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};
use splot_recon::{
    BitDepth, InterIntraMode, InterpolationFilter, PlaneSlice, SharedFrame, SubpelPredictParams,
};

use super::compound::InterPrediction;
use super::{
    EncoderSyntaxError, FrameStart, IntraTileSyntax, LeafBlock, Result, TileEnd, TransformBlock,
    TxPartition, TxType, rule,
};
use splot_decode::codec_shared::filters::ccso::CcsoUnitGrid;
use splot_decode::codec_shared::pipeline::inflight::RefFrameSlot;
use splot_decode::codec_shared::pipeline::{frame_ref_update_from_core, is_key_or_switch};
use splot_decode::codec_shared::prediction::inter::read_mv::AMVD_INDEX_TO_MVD;
use splot_decode::codec_shared::tile_payload::FrameSegmentIdMap;
use splot_decode::codec_shared::tile_payload::cdf::{
    FrameCdfSubset, TileCdfPolicyInput, TileCdfSelector, tile_cdf_save_policy,
};
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    inter_chroma_plane_tx_type, luma_transform_records_for_partition,
};
use splot_decode::codec_shared::tile_payload::partition_traversal::{
    DecodedLeafPublication, GeneralIntraLeafMode,
};
pub use splot_decode::encoder_syntax::{InterIntra, InterMode, InterModes, MotionVector};

use super::encoder_leaf::{
    EncoderInterCheckpoint, EncoderInterResidual, EncoderInterTile, EncoderMotion,
    EncoderSingleMotion, chroma_inter_tx_type, encoder_motion_field, encoder_skip_segment_ref,
    encoder_temporal_context,
};
pub(crate) use splot_decode::codec_shared::prediction::inter::RowReferences;
pub(crate) use splot_decode::codec_shared::prediction::inter::block::compound_path::FrameRefFacts;
use splot_decode::codec_shared::prediction::inter::{
    CcsoGridHandle, FrameCdfHandle, InterIntraPrediction, InterReferenceState, MotionFieldHandle,
    SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV, SINGLE_MODE_NEWMV, SegmentIdMapHandle, TIP_REF_FRAME,
    TemporalMvContext, hold_row_references, inter_residual_units, resolve_initial_frame_cdfs,
};
use splot_decode::codec_shared::reference::buffer::RuntimeReferenceBuffer;

#[path = "bridge.rs"]
mod bridge;
#[path = "tip_output.rs"]
mod tip_output;

/// `MV_PRECISION_EIGHTH_PEL`: motion vectors are in units of `1/8` sample.
pub const MV_PRECISION_EIGHTH_PEL: u8 = 6;
/// The nonzero magnitudes, in `1/8` samples, of an adaptive-MVD component
/// (§ 5.20.7.21).
pub const AMVD_STEPS: [i32; 8] = {
    let mut steps = [0; 8];
    let mut i = 0;
    while i < 8 {
        steps[i] = AMVD_INDEX_TO_MVD[i + 1];
        i += 1;
    }
    steps
};
/// The `interp_filter` values a block codes, in symbol order (§ 6.19.7.5).
pub const INTERP_FILTERS: [InterpolationFilter; 3] = [
    InterpolationFilter::EightTap,
    InterpolationFilter::EightTapSmooth,
    InterpolationFilter::EightTapSharp,
];

/// The decoder's § 7.23 reference buffer, filled with the encoder's filtered
/// reconstructions, saved CDFs and § 7.22 motion fields in coding order.
pub struct EncoderReferences {
    pub(super) sequence: SequenceHeader,
    pub(super) buffer: RuntimeReferenceBuffer,
    pub(super) frames: Vec<Option<SettledFrame>>,
    pub(super) state: InterReferenceState<u16>,
    /// An open-loop key frame was stored and no regular frame after it yet.
    pub(super) leading: bool,
    pub(super) backend: splot_core::simd::SimdBackend,
}

/// One coded frame: its filtered reconstruction, saved CDFs, motion field,
/// header, `CcsoBlks`, and saved `SegmentIds`, whose `ccso_params()`,
/// `ccso_blk` flags, and segment map a later frame may reuse (§ 7.21, § 7.23).
type SettledFrame = (
    SharedFrame<u16>,
    Arc<FrameCdfSubset>,
    Option<MotionFieldHandle>,
    Arc<FrameHeaderCore>,
    Option<Arc<CcsoUnitGrid>>,
    Option<Arc<FrameSegmentIdMap>>,
    Arc<crate::motion_search::MotionRefSlotCache>,
);

impl EncoderReferences {
    /// An empty buffer with the reference slots of `seq`. Its frames are whole
    /// coded frames: only the output of a decoder has the cropping window.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an incomplete sequence header.
    pub fn new(seq: &SequenceHeader) -> Result<Self> {
        let slots = seq.inter.num_ref_frames;
        let buffer =
            RuntimeReferenceBuffer::new(usize::from(slots)).map_err(rule("reference buffer"))?;
        let state = settled_state(&buffer, &[])?;
        let backend =
            crate::simd_backend().ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
        let mut sequence = seq.clone();
        sequence.general.cropping_window = CroppingWindow::default();
        Ok(Self {
            sequence,
            buffer,
            frames: Vec::new(),
            state,
            leading: false,
            backend,
        })
    }

    /// The same references, which [`Self::update`] can change on their own. The
    /// two share the samples and tables of every frame.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the reference state does not settle.
    pub fn fork(&self) -> Result<Self> {
        let frames: Vec<_> = self
            .frames
            .iter()
            .map(|frame| {
                let (samples, cdfs, motion, core, ccso, segments, cache) = frame.as_ref()?;
                Some((
                    samples.share(),
                    Arc::clone(cdfs),
                    motion.clone(),
                    Arc::clone(core),
                    ccso.clone(),
                    segments.clone(),
                    Arc::clone(cache),
                ))
            })
            .collect();
        Ok(Self {
            sequence: self.sequence.clone(),
            state: settled_state(&self.buffer, &frames)?,
            buffer: self.buffer.clone(), // splot-copy-ok: slot metadata without samples
            frames,
            leading: self.leading,
            backend: self.backend,
        })
    }

    /// Stores the coded frame `core` with its filtered reconstruction `frame`,
    /// the saved CDFs and motion field of its final `tiles`, in tile order,
    /// and its `ccso_blk` flags `ccso_blocks` (as [`apply_loop_filters`] takes
    /// them), in the slots its `refresh_frame_flags` name (§ 7.23), whose
    /// `RefMLayerId` and `RefTLayerId` become the frame's `(mlayer, tlayer)`.
    /// A closed-loop key frame invalidates every slot before refreshing
    /// (§ 5.18.2). `initial` is the [`Self::frame_start`] of `core`. A frame
    /// that refreshes no slot, or a sequence without `enable_ref_frame_mvs`,
    /// stores no motion field.
    ///
    /// [`apply_loop_filters`]: super::apply_loop_filters
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a header without the § 7.23 inputs or
    /// a tile count the header does not have.
    pub fn update(
        &mut self,
        core: &FrameHeaderCore,
        frame: SharedFrame<u16>,
        initial: &FrameStart,
        tiles: &[TileEnd],
        ccso_blocks: &[Vec<u8>],
        (mlayer, tlayer): (EmbeddedLayerId, splot_core::types::TemporalLayerId),
    ) -> Result<()> {
        let cdfs = Arc::new(saved_cdfs(&self.sequence, core, initial, tiles)?);
        let ccso = super::filters::ccso_unit_grid(&self.sequence, core, ccso_blocks)?;
        let stores_motion = core.refresh_frame_flags.is_some_and(|flags| flags != 0)
            && self.sequence.inter.enable_ref_frame_mvs;
        let motion = stores_motion
            .then(|| {
                encoder_motion_field(
                    &self.sequence,
                    core,
                    &self.state,
                    frame.bit_depth(),
                    tiles.iter().map(|tile| tile.motion.as_slice()),
                )
            })
            .transpose()
            .map_err(rule("motion field"))?;
        let segment_ids = if core
            .segmentation_params
            .is_some_and(|seg| seg.segmentation_enabled)
        {
            merge_frame_segment_ids(core, tiles)?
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
            ccso.map(Arc::new),
            segment_ids,
            Arc::default(),
        ));
        self.buffer.update(index, &update, is_key_or_switch(core));
        self.buffer.note_frame(core.obu_type, true, &update);
        self.leading = core.obu_type == ObuType::OpenLoopKey
            || (self.leading && !core.obu_type.is_regular_frame());
        self.settle()
    }

    /// Drops the frames no slot holds and derives the reference state of the
    /// next frame.
    pub(super) fn settle(&mut self) -> Result<()> {
        for (index, frame) in self.frames.iter_mut().enumerate() {
            if !self.buffer.retains(index) {
                *frame = None;
            }
        }
        self.state = settled_state(&self.buffer, &self.frames)?;
        Ok(())
    }

    /// Ends the leading frames of an open-loop key frame before the first
    /// regular frame is coded: the slots the key frame did not refresh become
    /// invalid (§ 5.18.1), as the decoder makes them at that frame's header.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the reference state does not settle.
    pub fn end_leading_frames(&mut self) -> Result<()> {
        if !core::mem::take(&mut self.leading) {
            return Ok(());
        }
        self.buffer
            .prepare_for_frame(ObuType::RegularTileGroup, true);
        self.settle()
    }

    /// Marks every slot of embedded layer 0 as a restricted reference before
    /// an `OBU_SWITCH` with `restricted_prediction_switch = 1` codes, as the
    /// decoder marks them at its header (§ 5.18.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the reference state does not settle.
    #[cold]
    #[inline(never)]
    pub fn restrict_for_switch(&mut self) -> Result<()> {
        let presence = self.sequence.general.mlayer_dependency_map.presence_map();
        self.buffer
            .restrict_references_for_switch(EmbeddedLayerId::from_bits(0), presence);
        self.settle()
    }

    /// Records a show-existing frame of `slot` with OBU type `obu_type`
    /// (`OBU_REGULAR_SEF` or `OBU_LEADING_SEF`) in its own temporal unit
    /// (§ 7.21): with `derive_sef_order_hint = 1` when `derive`, else with an
    /// explicit `sef_order_hint`, whose output leaves the frame's own output
    /// untouched (§ 7.21.4). A regular one after an open-loop key frame ends
    /// its leading frames (§ 5.18.1).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `derive` and `slot` holds no hidden
    /// frame that is still waiting for output.
    pub fn show_existing(&mut self, slot: u32, derive: bool, obu_type: ObuType) -> Result<()> {
        self.buffer.prepare_for_frame(obu_type, true);
        if derive {
            self.buffer
                .mark_sef_derive_output(slot, false)
                .map_err(rule("show-existing frame"))?;
        }
        self.buffer.note_show_existing();
        if obu_type.is_regular_frame() && core::mem::take(&mut self.leading) {
            self.settle()?;
        }
        Ok(())
    }

    pub(crate) fn ref_slot_cache(
        &self,
        slot: u32,
    ) -> Option<Arc<crate::motion_search::MotionRefSlotCache>> {
        let index = self.buffer.frame_index_for_slot(slot).ok()?;
        let (_, _, _, _, _, _, cache) = self.frames.get(index)?.as_ref()?;
        Some(Arc::clone(cache))
    }

    /// `RefTLayerId` of `slot` (§ 7.23); `None` outside the slots.
    #[must_use]
    pub fn slot_tlayer_id(&self, slot: u32) -> Option<splot_core::types::TemporalLayerId> {
        self.state.metadata.slot_tlayer_id(slot as usize)
    }

    /// `RefMLayerId` of `slot` (§ 7.23); `None` outside the slots.
    #[must_use]
    pub fn slot_mlayer_id(&self, slot: u32) -> Option<EmbeddedLayerId> {
        self.state.metadata.slot_mlayer_id(slot as usize)
    }

    /// The reference state the next frame header parses with.
    #[must_use]
    pub fn header_view(&self) -> &ReferenceHeaderState {
        &self.state.header_state
    }

    /// Whether the frame `core` has the past/future reference pair TIP needs
    /// (§ 7.12.2); a frame without one must code `TIP_FRAME_DISABLED`, since
    /// the decoder reads `tip_mode` in every TIP frame.
    #[must_use]
    pub fn tip_pair_available(&self, core: &FrameHeaderCore) -> bool {
        splot_decode::codec_shared::prediction::inter::tip_pair_available(core, &self.state)
    }

    /// The CDFs and projected motion field the frame `core` starts from
    /// (§ 5.18.2, § 7.9), which every tile of the frame and [`Self::update`]
    /// take.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] when the primary reference holds
    /// no saved CDFs or a reference holds no motion field.
    pub fn frame_start(&self, core: &FrameHeaderCore) -> Result<FrameStart> {
        let prev_segment_ids = if core
            .segmentation_params
            .is_some_and(|seg| seg.segmentation_enabled && seg.segmentation_temporal_update)
        {
            self.compatible_primary_segment_map(core)
        } else {
            None
        };
        Ok(FrameStart {
            cdfs: resolve_initial_frame_cdfs(
                core,
                &self.sequence,
                &self.state,
                None,
                ByteOffset::new(0),
            )
            .map_err(rule("initial CDFs"))?,
            temporal: encoder_temporal_context(
                self.backend,
                &self.sequence,
                core,
                &self.state,
                super::intra::sequence_bit_depth(&self.sequence),
            )
            .map_err(rule("temporal motion field"))?,
            user_qm: None,
            prev_segment_ids,
        })
    }

    /// Whether `core` is an inter non-switch frame whose derived primary
    /// reference holds a saved segment map with the same coded MI dimensions
    /// (§ 5.18.7.1, § 7.21), so `segmentation_temporal_update = 1` predicts
    /// from it.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub fn has_compatible_primary_segment_map(&self, core: &FrameHeaderCore) -> bool {
        self.compatible_primary_segment_map(core).is_some()
    }

    /// `(list_ref_idx, slot)` of the `skip_segment_ref` (§ 5.20.7.10) of inter
    /// frame `core` when that reference has the same coded dimensions as `core`.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub fn skip_segment_ref_slot(&self, core: &FrameHeaderCore) -> Option<(usize, u32)> {
        let size = core.frame_size?;
        let (list_idx, slot) = encoder_skip_segment_ref(core, &self.state)?;
        let slot_usize = usize::try_from(slot).ok()?;
        let same_size = self
            .state
            .header_state
            .slot_facts_or_default(slot_usize)
            .is_some_and(|f| f.width == size.width && f.height == size.height);
        same_size.then_some((list_idx, slot))
    }

    #[cold]
    #[inline(never)]
    fn compatible_primary_segment_map(
        &self,
        core: &FrameHeaderCore,
    ) -> Option<Arc<FrameSegmentIdMap>> {
        if core.frame_is_intra == Some(true) || core.frame_type == Some(FrameType::Switch) {
            return None;
        }
        let size = core.frame_size?;
        let mi_rows = 2 * (size.height as usize).div_ceil(8);
        let mi_cols = 2 * (size.width as usize).div_ceil(8);
        let inter = core.inter.as_ref()?;
        let derived = self.primary_ref_frame(core)?;
        let slot = usize::try_from(*inter.ref_frame_idx.get(usize::from(derived))?).ok()?;
        let map = self
            .state
            .metadata
            .ref_segment_ids
            .get(slot)?
            .as_ref()?
            .product()?;
        (map.dimensions() == (mi_rows, mi_cols)).then(|| Arc::clone(map))
    }

    /// The `primary_ref_frame` of the inter frame `core`: the coded value,
    /// or for `PRIMARY_REF_CHOOSE` the reference that § 5.18.2
    /// `choose_primary_secondary_ref_frame` derives (`PRIMARY_REF_NONE` when
    /// none qualifies). `None` for a frame without an inter header.
    pub fn primary_ref_frame(&self, core: &FrameHeaderCore) -> Option<u8> {
        let inter = core.inter.as_ref()?;
        if inter.signal_primary_ref_frame != Some(false) {
            return inter.primary_ref_frame;
        }
        self.chosen_primary_ref_frame(core)
    }

    /// The `primary_ref_frame` that § 5.18.2 `choose_primary_secondary_ref_frame`
    /// derives for `core` under `PRIMARY_REF_CHOOSE` (`PRIMARY_REF_NONE` when
    /// none qualifies). `None` for a frame without an inter header.
    pub fn chosen_primary_ref_frame(&self, core: &FrameHeaderCore) -> Option<u8> {
        let inter = core.inter.as_ref()?;
        let state = &self.state;
        let (derived, _) =
            splot_decode::codec_shared::prediction::inter::cross_frame::choose_primary_secondary_ref_frame(
                Some(false),
                None,
                &inter.ref_frame_idx,
                &state.header_state,
                core.quantization_params.map_or(0, |q| q.base_q_idx),
                i32::try_from(core.display_order_hint().unwrap_or(0)).unwrap_or(i32::MAX),
            );
        Some(derived)
    }

    /// The saved `ccso_params()` of reference `slot` (§ 7.23), which a plane
    /// of a later frame loads with `reuse_ccso`; `None` for a slot without
    /// them.
    pub fn ccso_params(&self, slot: u32) -> Option<&splot_core::headers::frame::CcsoParams> {
        self.state
            .ref_ccso_headers
            .get(usize::try_from(slot).ok()?)?
            .as_deref()?
            .ccso_params
            .as_ref()
    }

    /// Whether § 6.17.7.8 lets `plane` of the frame `core` reuse the CCSO
    /// parameters of `slot`, and with `sb_reuse_ccso` its `ccso_blk` flags.
    pub fn ccso_is_reusable(
        &self,
        core: &FrameHeaderCore,
        slot: u32,
        plane: usize,
        sb_reuse_ccso: bool,
    ) -> bool {
        self.state
            .header_state
            .valid_facts(slot as usize)
            .is_some_and(|facts| {
                facts
                    .ccso_reuse_defect(core, &self.sequence, plane, sb_reuse_ccso)
                    .is_none()
            })
    }

    /// The saved `ccso_blk` flags of `plane`, one per CCSO unit in raster
    /// order, that `sb_reuse_ccso` with `ccso_ref_idx = ref_index` loads into
    /// the frame `core` (§ 5.18.7.12); `None` when the reference has none that
    /// it can reuse.
    pub fn ccso_saved_blocks(
        &self,
        core: &FrameHeaderCore,
        ref_index: u32,
        plane: usize,
    ) -> Option<&[u8]> {
        let slot = *core.inter.as_ref()?.ref_frame_idx.get(ref_index as usize)?;
        if !self.ccso_is_reusable(core, slot, plane, true) {
            return None;
        }
        self.state
            .ref_ccso_unit_grids
            .get(slot as usize)?
            .as_ref()?
            .product()?
            .as_deref()?
            .plane_blocks(plane)
    }

    /// `core` with the parameters of each `reuse_ccso` plane loaded from its
    /// reference (§ 5.18.7.12 `load_ccso_params`), as the decoder loads them.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a `ccso_ref_idx` outside the
    /// references or a reference that § 6.17.7.8 does not let it reuse.
    pub fn resolve_ccso_reuse(&self, core: &mut FrameHeaderCore) -> Result<()> {
        splot_decode::codec_shared::prediction::inter::resolve_ccso_reference_reuse(
            core,
            &self.sequence,
            &self.state,
            ByteOffset::new(0),
            None,
        )
        .map_err(rule("ccso reuse"))
    }

    /// A fresh reference state for one tile.
    fn tile_state(&self) -> Result<InterReferenceState<u16>> {
        settled_state(&self.buffer, &self.frames)
    }

    /// Holds every reference frame's planes and scaling factors once per frame.
    pub(crate) fn hold_row_references<'a>(
        &'a self,
        core: &FrameHeaderCore,
        facts_slot: &'a mut Option<FrameRefFacts>,
    ) -> Option<RowReferences<'a, u16>> {
        let inter = core.inter.as_ref()?;
        if inter.ref_frame_idx.is_empty() {
            return None;
        }
        let facts = facts_slot.insert(FrameRefFacts::new(
            core,
            &self.state,
            &inter.ref_frame_idx,
            inter.ref_frame_idx.len(),
        ));
        Some(hold_row_references(
            &self.state,
            (&inter.ref_frame_idx, facts),
            |_| true,
        ))
    }
}

/// The § 7.23 saved CDFs of the frame `core` of `sequence` that started from
/// `initial` and whose tiles ended with `tiles`.
fn saved_cdfs(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    initial: &FrameStart,
    tiles: &[TileEnd],
) -> Result<FrameCdfSubset> {
    let info = core
        .tile_info
        .as_ref()
        .ok_or(EncoderSyntaxError::Unsupported("missing tile info"))?;
    let tq = &sequence.transform_quant_entropy;
    let input = TileCdfPolicyInput::new(
        info.tile_cols,
        info.tile_rows,
        tq.enable_avg_cdf,
        tq.avg_cdf_type != 0,
        info.context_update_tile_id,
    );
    if tiles.len() != super::tile_count(core) {
        return Err(EncoderSyntaxError::Unsupported(
            "a tile count the frame does not have",
        ));
    }
    let policies = (0..tiles.len() as u32)
        .map(|tile| tile_cdf_save_policy(input, tile).map(|policy| (tile, policy)))
        .collect::<core::result::Result<Vec<_>, _>>()
        .map_err(rule("tile CDF save policy"))?;
    let mut saved = FrameCdfSubset::from_defaults();
    saved.fold_frame_end(
        &initial.cdfs,
        policies
            .into_iter()
            .zip(tiles)
            .map(|((tile, policy), end)| (tile, &end.cdfs, policy)),
    );
    Ok(saved)
}

/// The reference state of `buffer` over settled `frames` with their saved
/// CDFs and motion fields.
fn settled_state(
    buffer: &RuntimeReferenceBuffer,
    frames: &[Option<SettledFrame>],
) -> Result<InterReferenceState<u16>> {
    let mut state = buffer
        .state_from(|slot, index| {
            let (frame, ..) = frames
                .get(index)
                .and_then(Option::as_ref)
                .ok_or(splot_decode::error::DecodeReferenceStateError::MissingFrame { slot })?;
            Ok((RefFrameSlot::completed(frame.share()), None))
        })
        .map_err(rule("reference state"))?;
    let settled = |slot: usize| {
        buffer
            .frame_index_for_slot(slot as u32)
            .ok()
            .and_then(|index| frames.get(index)?.as_ref())
    };
    let metadata = &mut state.metadata;
    for (slot, (cdfs, motion)) in metadata
        .ref_frame_cdfs
        .iter_mut()
        .zip(metadata.ref_motion_fields.iter_mut())
        .enumerate()
    {
        if let Some((_, saved, field, ..)) = settled(slot) {
            *cdfs = Some(FrameCdfHandle::settled(Arc::clone(saved)));
            motion.clone_from(field);
        }
    }
    for (slot, ((ccso, blocks), seg_ids)) in metadata
        .ref_ccso_headers
        .iter_mut()
        .zip(metadata.ref_ccso_unit_grids.iter_mut())
        .zip(metadata.ref_segment_ids.iter_mut())
        .enumerate()
    {
        if let Some((_, _, _, header, grid, seg_map, _)) = settled(slot) {
            *ccso = Some(Arc::clone(header));
            *blocks = Some(CcsoGridHandle::settled(grid.clone()));
            *seg_ids = seg_map
                .as_ref()
                .map(|map| SegmentIdMapHandle::settled(Arc::clone(map)));
        }
    }
    Ok(state)
}

#[cold]
#[inline(never)]
fn merge_frame_segment_ids(
    core: &FrameHeaderCore,
    tiles: &[TileEnd],
) -> Result<Option<Arc<FrameSegmentIdMap>>> {
    let size = core
        .frame_size
        .ok_or(EncoderSyntaxError::Unsupported("missing frame size"))?;
    let mi_rows = 2 * (size.height as usize).div_ceil(8);
    let mi_cols = 2 * (size.width as usize).div_ceil(8);
    let mut map = FrameSegmentIdMap::default();
    map.reset(mi_rows, mi_cols)
        .map_err(rule("segment id map"))?;
    for tile in tiles {
        if let Some(ids) = tile.segment_ids.as_ref() {
            map.merge_tile(ids);
        }
    }
    Ok(Some(Arc::new(map)))
}

pub(super) fn interintra_prediction(interintra: InterIntra) -> Result<InterIntraPrediction> {
    let mode = match interintra.mode {
        0 => InterIntraMode::Dc,
        1 => InterIntraMode::Vertical,
        2 => InterIntraMode::Horizontal,
        3 => InterIntraMode::Smooth,
        _ => return Err(EncoderSyntaxError::Unsupported("interintra_mode")),
    };
    Ok(match interintra.wedge {
        Some(wedge_index) => InterIntraPrediction::WedgeMask { mode, wedge_index },
        None => InterIntraPrediction::SmoothMask { mode },
    })
}

/// The single-reference vectors of one leaf and list reference, see
/// [`IntraTileSyntax::single_mvs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingleMvs {
    /// The `GLOBALMV` vector.
    pub global: MotionVector,
    /// The `NEARMV` vector of each `RefMvIdx` below
    /// [`IntraTileSyntax::drl_count`].
    pub near: Vec<MotionVector>,
    /// The `NEWMV` base of each `RefMvIdx`, see [`IntraTileSyntax::newmv_base`].
    pub new_bases: Vec<MotionVector>,
    /// The § 7.12 stack in DRL order: spatial, temporal and bank candidates.
    pub stack: Vec<MotionVector>,
}

/// The inter state of one tile, `None` in an intra frame without intra block
/// copy.
pub(super) struct InterLeafState {
    pub(super) tile: EncoderInterTile,
    planned: Option<PlannedInter>,
    residual_cache: EncoderInterResidual,
}

/// The inter leaf being coded.
struct PlannedInter {
    leaf: LeafBlock,
    motion: EncoderMotion,
    mvs: [MotionVector; 2],
    residual: EncoderInterResidual,
    /// `use_intrabc`: an IntraBC block transforms without DDT (§ 7.15.4).
    use_intrabc: bool,
    /// The `morph_pred` of an IntraBC leaf.
    morph: bool,
}

/// The saved inter state of one region.
pub(super) type InterSnapshot = Option<EncoderInterCheckpoint>;

impl InterLeafState {
    /// The motion of the planned inter leaf.
    pub(super) fn planned_motion(&self) -> Option<EncoderMotion> {
        self.planned.as_ref().map(|planned| planned.motion)
    }

    /// `None` for an intra frame.
    pub(super) fn new(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        refs: &EncoderReferences,
        temporal: Option<Arc<TemporalMvContext>>,
        tile: (core::ops::Range<usize>, core::ops::Range<usize>),
        (qindex, bit_depth): (u32, BitDepth),
    ) -> Result<Option<Self>> {
        if core.frame_is_intra == Some(true) {
            if core.allow_intrabc != Some(true) {
                return Ok(None);
            }
            let tile = EncoderInterTile::new_intrabc(
                seq,
                core,
                refs.tile_state()?,
                tile,
                (qindex, bit_depth),
            )
            .map_err(EncoderSyntaxError::Unsupported)?;
            return Ok(Some(Self {
                tile,
                planned: None,
                residual_cache: EncoderInterResidual::default(),
            }));
        }
        let tile = EncoderInterTile::new(
            seq,
            core,
            refs.tile_state()?,
            temporal,
            tile,
            (qindex, bit_depth),
        )
        .map_err(EncoderSyntaxError::Unsupported)?;
        Ok(Some(Self {
            tile,
            planned: None,
            residual_cache: EncoderInterResidual::default(),
        }))
    }

    #[inline]
    fn recycle_planned(&mut self) {
        if let Some(mut old) = self.planned.take() {
            old.residual.clear();
            self.residual_cache = old.residual;
        }
    }

    /// Resets tile-local inter state so a wavefront row facade can search another row.
    pub(super) fn reset_for_row(
        &mut self,
        rows: core::ops::Range<usize>,
        cols: core::ops::Range<usize>,
        qindex: u32,
    ) -> Result<()> {
        self.planned = None;
        self.tile
            .reset_for_row(rows, cols, qindex)
            .map_err(EncoderSyntaxError::Unsupported)
    }
}

impl IntraTileSyntax {
    /// Whether `leaf` may code an intra block: an inter frame infers
    /// `is_inter = 1` for a block whose chroma is coded with another block.
    #[must_use]
    pub fn intra_allowed(&self, leaf: &LeafBlock) -> bool {
        !self.inter_frame() || !leaf.frontier.shared_mixed_chroma_ref_forces_inter()
    }

    /// Whether `leaf` may code a single-reference inter block.
    #[must_use]
    pub fn inter_allowed(&self, leaf: &LeafBlock) -> bool {
        self.inter_frame()
            && !leaf.frontier.is_luma_part()
            && !leaf.frontier.is_chroma_part()
            && (self.bru_ref().is_none() || self.reference_count() > 1)
    }

    /// Whether `leaf` may predict from the TIP frame (§ 7.10.6): an
    /// [`InterModes`] whose `ref_frame` is [`Self::reference_count`] then
    /// codes `tip_mode` with `NEARMV` or `NEWMV` over the TIP stack.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid block size.
    pub fn tip_allowed(&self, leaf: &LeafBlock) -> Result<bool> {
        Ok(match &self.inter {
            Some(inter) if self.inter_allowed(leaf) => inter.tile.tip_allowed(&leaf.frontier),
            _ => false,
        })
    }

    /// Whether a TIP block of `(width, height)` samples predicts in units of
    /// 16x16, not 8x8, samples (§ 7.13.3.1).
    pub(crate) fn tip_16x16_units(&self, (width, height): (usize, usize)) -> bool {
        (self.inter.as_ref()).is_some_and(|inter| inter.tile.tip_16x16_units(width / 4, height / 4))
    }

    /// The luma transform blocks of the TIP `NEARMV` prediction of `leaf` with
    /// `tip_global_wtd_index = weight` (§ 7.13.3.1), each with its row-major
    /// samples, for a frame-level weight choice. The prediction overwrites the
    /// leaf's samples and the planned leaf, so call it before the search of
    /// the tile.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] where `leaf` cannot code TIP or for a
    /// weight index above 7.
    pub fn tip_prediction(
        &mut self,
        leaf: &LeafBlock,
        weight: u8,
    ) -> Result<Vec<(TransformBlock, Vec<u16>)>> {
        if !self.tip_allowed(leaf)? || weight > 7 {
            return Err(EncoderSyntaxError::Unsupported("TIP prediction here"));
        }
        let modes = InterModes {
            ref_frame: self.reference_count(),
            mode: InterMode::Near,
            drl: 0,
            mv: MotionVector::default(),
            filter: InterpolationFilter::EightTap,
            precision: None,
            amvd: false,
            interintra: None,
            bawp: None,
        };
        let previous = self.inter_state()?.tile.set_tip_weight(Some(weight));
        let predicted = self.luma_prediction(leaf, InterPrediction::Single(modes));
        self.inter_state()?.tile.set_tip_weight(previous);
        predicted
    }

    /// The luma transform blocks of the decoder's prediction of `prediction`
    /// at `leaf`, refinement included, each with its row-major samples. The
    /// prediction overwrites the leaf's luma and clears the planned leaf. The
    /// blocks of a lossless leaf are not split into its coded 4x4 units, whose
    /// SATD has half the scale of the 8x8 units of other predictions.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a prediction `leaf` cannot code.
    pub fn luma_prediction(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<Vec<(TransformBlock, Vec<u16>)>> {
        self.inter_state()?.tile.luma_only = true;
        let planned = self.plan_inter_leaf(leaf, prediction);
        self.inter_state()?.tile.luma_only = false;
        let mut out = Vec::new();
        for tx in planned?.into_iter().filter(|tx| tx.plane == 0) {
            out.push((tx, self.reconstruction(&tx)?));
        }
        self.clear_inter_plan();
        Ok(out)
    }

    /// Whether a single-reference leaf `leaf` reads `inter_intra`, and
    /// whether it reads `wedge_interintra` (§ 5.20.7.14, § 5.20.7.15).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] in an intra frame.
    pub fn interintra_reads(&self, leaf: &LeafBlock) -> Result<(bool, bool)> {
        Ok(self.inter_ref()?.tile.interintra_reads(&leaf.frontier))
    }

    /// Whether the single-reference leaf `leaf` coding `modes` reads
    /// `use_bawp` (§ 5.20.7.6); `modes` itself is coded without BAWP.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn bawp_reads(&mut self, leaf: &LeafBlock, modes: InterModes) -> Result<bool> {
        let single = self.single_motion(
            leaf,
            InterModes {
                bawp: None,
                interintra: None,
                ..modes
            },
        )?;
        self.inter_ref()?
            .tile
            .bawp_reads(&leaf.frontier, single)
            .map_err(rule("use_bawp"))
    }

    /// Whether the BAWP of the single-reference `modes` at `leaf` keeps its
    /// § 7.13.3.25 template inside the reference; `true` without BAWP.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn bawp_fits(&mut self, leaf: &LeafBlock, modes: InterModes) -> Result<bool> {
        let Some(bawp) = modes.bawp else {
            return Ok(true);
        };
        let single = self.single_motion(
            leaf,
            InterModes {
                bawp: None,
                ..modes
            },
        )?;
        self.inter_state()?
            .tile
            .bawp_conformant(&leaf.frontier, single, bawp.chroma)
            .map_err(rule("BAWP"))
    }

    /// `NumTotalRefs`; `0` in an intra frame.
    #[must_use]
    pub fn reference_count(&self) -> usize {
        self.inter
            .as_ref()
            .map_or(0, |inter| inter.tile.num_total_refs())
    }

    /// Reference slot index for `ref_frame`.
    pub(crate) fn ref_slot(&self, ref_frame: usize) -> Option<u32> {
        self.inter.as_ref()?.tile.ref_slot(ref_frame)
    }

    /// Bitmask of active references that lie after the current frame; `0` in an intra frame.
    #[must_use]
    pub fn ref_backward_mask(&self) -> u16 {
        self.inter
            .as_ref()
            .map_or(0, |inter| inter.tile.ref_backward_mask())
    }

    /// The number of `RefMvIdx` values `NEARMV` and `NEWMV` can code.
    #[must_use]
    pub fn drl_count(&self) -> usize {
        self.inter
            .as_ref()
            .map_or(0, |inter| inter.tile.max_drl_bits_minus_1() as usize + 2)
    }

    /// The frame `MvPrecision`; see [`MV_PRECISION_EIGHTH_PEL`].
    #[must_use]
    pub fn mv_precision(&self) -> u8 {
        self.inter
            .as_ref()
            .map_or(MV_PRECISION_EIGHTH_PEL, |inter| inter.tile.precision())
    }

    /// The `NEWMV` difference step in `1/8` samples.
    #[must_use]
    pub fn mv_step(&self) -> i32 {
        1 << MV_PRECISION_EIGHTH_PEL.saturating_sub(self.mv_precision())
    }

    /// The `NEWMV` difference step of `modes` in `1/8` samples: the step of
    /// its block precision.
    #[must_use]
    pub fn newmv_step(&self, modes: &InterModes) -> i32 {
        let precision = modes.precision.unwrap_or_else(|| self.mv_precision());
        1 << MV_PRECISION_EIGHTH_PEL.saturating_sub(precision)
    }

    /// The block precisions below the frame precision that a `NEWMV` at
    /// `leaf` can code, finest first; empty without `enable_flex_mvres`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] in an intra frame.
    pub fn newmv_precisions(&self, leaf: &LeafBlock) -> Result<Vec<u8>> {
        Ok(self.inter_ref()?.tile.newmv_precisions(&leaf.frontier))
    }

    /// Whether a `NEWMV` may code adaptive MVD (`enable_adaptive_mvd`).
    #[must_use]
    pub fn adaptive_mvd(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| inter.tile.enable_adaptive_mvd())
    }

    /// The `NEWMV` base vector of the reference, DRL index, block precision
    /// and `amvd` of `modes` at `leaf`: a `NEWMV` vector is this plus a
    /// multiple of [`Self::newmv_step`] per component, or with `amvd` plus
    /// zero or `±` an [`AMVD_STEPS`] entry per component.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a reference or index `leaf` cannot code.
    pub fn newmv_base(&mut self, leaf: &LeafBlock, modes: InterModes) -> Result<MotionVector> {
        let near = InterModes {
            mode: InterMode::Near,
            bawp: None,
            ..modes
        };
        let motion = EncoderSingleMotion {
            mode: SINGLE_MODE_NEWMV,
            precision: modes.precision,
            use_amvd: modes.amvd,
            ..self.single_motion(leaf, near)?
        };
        let tile = &mut self.inter_state()?.tile;
        tile.motion_vector(&leaf.frontier, motion)
            .map_err(rule("motion vector"))
    }

    /// The vectors the single-reference modes code at `leaf` from list
    /// reference `ref_frame`, and the § 7.12 stack they come from, as the
    /// decoder resolves them from one stack.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a reference `leaf` cannot code.
    pub fn single_mvs(&mut self, leaf: &LeafBlock, ref_frame: usize) -> Result<SingleMvs> {
        let ref_frame = if ref_frame == self.reference_count() && self.tip_allowed(leaf)? {
            TIP_REF_FRAME
        } else {
            i8::try_from(ref_frame)
                .ok()
                .filter(|_| ref_frame < self.reference_count())
                .ok_or(EncoderSyntaxError::Unsupported("reference index"))?
        };
        let drls = self.drl_count();
        let tile = &mut self.inter_state()?.tile;
        Ok(tile.single_mvs(&leaf.frontier, ref_frame, drls))
    }

    /// Plans the inter leaf `leaf` under `prediction`: predicts it into the
    /// frame and returns its transform blocks in § 5.20.7.23 order, each 64x64
    /// luma chunk before its chroma. Chroma blocks hold the type `DCT_DCT`
    /// luma blocks imply; see [`Self::inter_chroma_tx_type`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a prediction `leaf` cannot code.
    pub fn plan_inter_leaf(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<Vec<TransformBlock>> {
        self.plan_inter_leaf_partitioned(leaf, prediction, TxPartition::None)
    }

    /// [`Self::plan_inter_leaf`] with the luma transform split by `partition`,
    /// one of [`Self::luma_tx_partitions`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a prediction or a partition the leaf
    /// cannot code.
    pub fn plan_inter_leaf_partitioned(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        partition: TxPartition,
    ) -> Result<Vec<TransformBlock>> {
        self.plan_inter_leaf_partitioned_with_refs(leaf, prediction, partition, None)
    }

    pub(crate) fn plan_inter_leaf_partitioned_with_refs(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        partition: TxPartition,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<Vec<TransformBlock>> {
        let mut blocks = Vec::with_capacity(8);
        self.plan_inter_leaf_partitioned_into_with_refs(
            leaf,
            prediction,
            partition,
            row_refs,
            &mut blocks,
        )?;
        Ok(blocks)
    }

    pub(crate) fn plan_inter_leaf_partitioned_into_with_refs(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        partition: TxPartition,
        row_refs: Option<&RowReferences<'_, u16>>,
        blocks: &mut Vec<TransformBlock>,
    ) -> Result<()> {
        let split = self.partitioned_tx_size(leaf, partition)?;
        if !self.inter_allowed(leaf) {
            return Err(EncoderSyntaxError::Unsupported("an inter block here"));
        }
        let motion = self.motion(leaf, prediction)?;
        self.plan_motion_leaf_into_with_refs(
            leaf,
            (motion, None),
            (partition, split),
            row_refs,
            blocks,
        )
    }

    /// Plans the leaf `leaf` of `motion` with the luma transform split by
    /// `partition` into `split`: an inter prediction, or with `intrabc` the
    /// intra block copy of that block vector, whose `motion` names the
    /// IntraBC reference.
    pub(super) fn plan_motion_leaf(
        &mut self,
        leaf: &LeafBlock,
        motion_and_intrabc: (EncoderMotion, Option<(MotionVector, bool)>),
        partition_split: (TxPartition, Option<usize>),
    ) -> Result<Vec<TransformBlock>> {
        self.plan_motion_leaf_with_refs(leaf, motion_and_intrabc, partition_split, None)
    }

    pub(super) fn plan_motion_leaf_with_refs(
        &mut self,
        leaf: &LeafBlock,
        motion_and_intrabc: (EncoderMotion, Option<(MotionVector, bool)>),
        partition_split: (TxPartition, Option<usize>),
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<Vec<TransformBlock>> {
        let mut blocks = Vec::with_capacity(8);
        self.plan_motion_leaf_into_with_refs(
            leaf,
            motion_and_intrabc,
            partition_split,
            row_refs,
            &mut blocks,
        )?;
        Ok(blocks)
    }

    fn plan_motion_leaf_into_with_refs(
        &mut self,
        leaf: &LeafBlock,
        (motion, intrabc): (EncoderMotion, Option<(MotionVector, bool)>),
        (partition, split): (TxPartition, Option<usize>),
        row_refs: Option<&RowReferences<'_, u16>>,
        blocks: &mut Vec<TransformBlock>,
    ) -> Result<()> {
        let (mi_rows, mi_cols) = self.mi_dimensions();
        self.recon.set_leaf(None);
        self.plan_cctx(leaf);
        self.fsc_leaf = false;
        self.dpcm_leaf = [None; 2];
        let chroma = self.chroma;
        let state = self.inter.as_mut().ok_or(INTRA_FRAME)?;
        state.recycle_planned();
        let workspace = &mut self.recon.workspace;
        let backend = self.backend;
        let mvs = if self.skip_pixel_recon && intrabc.is_none() {
            state.tile.resolve_mvs_with_refs(&leaf.frontier, motion)
        } else {
            match intrabc {
                None => state.tile.predict_with_refs(
                    backend,
                    &leaf.frontier,
                    motion,
                    workspace,
                    (&self.recon.block_decoded, self.tools.enable_ibp),
                    row_refs,
                ),
                Some((mv, morph)) => state
                    .tile
                    .predict_intrabc(backend, &leaf.frontier, mv, morph, workspace)
                    .map(|()| [mv, MotionVector::default()]),
            }
        }
        .map_err(rule("inter prediction"))?;
        let units = inter_residual_units(&leaf.frontier, chroma, self.tools.lossless)
            .map_err(rule("inter residual"))?;
        let (sub_x, sub_y) = chroma.subsampling();
        blocks.clear();
        if let (Some(tx_size), true) = (split, partition != TxPartition::None) {
            let records = luma_transform_records_for_partition(
                leaf.frontier.c * 4,
                leaf.frontier.r * 4,
                tx_size,
                partition,
            )
            .map_err(rule("transform partition"))?;
            for record in records {
                if record.y / 4 < mi_rows && record.x / 4 < mi_cols {
                    blocks.push(TransformBlock {
                        tx_type: TxType::DctDct,
                        plane: 0,
                        x: record.x,
                        y: record.y,
                        tx_size: record.tx_size,
                        fills_block: false,
                        ist: super::Ist::OFF,
                        cctx: 0,
                    });
                }
            }
            for (plane, x, y, tx_size, fills_block) in units {
                if plane > 0
                    && x < (mi_cols * 4) >> u8::from(sub_x)
                    && y < (mi_rows * 4) >> u8::from(sub_y)
                {
                    blocks.push(TransformBlock {
                        tx_type: TxType::DctDct,
                        plane,
                        x,
                        y,
                        tx_size,
                        fills_block,
                        ist: super::Ist::OFF,
                        cctx: 0,
                    });
                }
            }
        } else {
            for (plane, x, y, tx_size, fills_block) in units {
                let (sx, sy) = if plane > 0 {
                    (sub_x, sub_y)
                } else {
                    (false, false)
                };
                if x < (mi_cols * 4) >> u8::from(sx) && y < (mi_rows * 4) >> u8::from(sy) {
                    blocks.push(TransformBlock {
                        tx_type: TxType::DctDct,
                        plane,
                        x,
                        y,
                        tx_size,
                        fills_block,
                        ist: super::Ist::OFF,
                        cctx: 0,
                    });
                }
            }
        }
        if self.tools.lossless {
            self.lossless_tx_size_leaf = core::mem::take(&mut self.next_lossless_tx_size);
            let luma = lossless_luma_tx_size(leaf, self.lossless_tx_size_leaf)?;
            if !state.tile.luma_only {
                *blocks = lossless_units(blocks, (mi_cols * 4, mi_rows * 4), (sub_x, sub_y), luma)?;
            }
        }
        let mut residual = core::mem::take(&mut state.residual_cache);
        residual.clear();
        state.planned = Some(PlannedInter {
            leaf: *leaf,
            motion,
            mvs,
            residual,
            use_intrabc: intrabc.is_some(),
            morph: intrabc.is_some_and(|(_, morph)| morph),
        });
        for index in 0..blocks.len() {
            if blocks[index].plane > 0 {
                blocks[index].tx_type =
                    self.inter_chroma_tx_type(leaf, &blocks[..index], &blocks[index])?;
            }
        }
        Ok(())
    }

    /// The type of chroma block `chroma` of the planned inter leaf `leaf`
    /// after its blocks `before`, whose luma blocks each code their `tx_type`
    /// (`DCT_DCT` when all zero); IDTX in a lossless leaf with
    /// `lossless_tx_size = 1` (§ 5.20.7.29).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid block.
    pub fn inter_chroma_tx_type(
        &self,
        leaf: &LeafBlock,
        before: &[TransformBlock],
        chroma: &TransformBlock,
    ) -> Result<TxType> {
        let lossless = self.tools.lossless;
        if lossless && self.lossless_tx_size_leaf {
            return Ok(TxType::Idtx);
        }
        let collocated = chroma_inter_tx_type(
            &leaf.frontier,
            self.chroma,
            before
                .iter()
                .filter(|tx| tx.plane == 0)
                .map(|tx| (tx.x, tx.y, tx.tx_size, tx.tx_type as usize)),
            (chroma.x, chroma.y),
            lossless && self.lossless_chroma_reads_leaf_start(leaf),
        )
        .map_err(rule("chroma transform type"))?;
        if lossless {
            return super::intra::tx_type_from_value(collocated);
        }
        super::intra::tx_type_from_value(
            inter_chroma_plane_tx_type(
                chroma.plane,
                chroma.tx_size,
                collocated,
                self.tools.enable_chroma_dctonly,
            )
            .map_err(rule("chroma transform type"))?,
        )
    }

    /// Whether chroma of the lossless inter `leaf` takes the type of the
    /// leaf's first luma block (§ 5.20.7.29): in an intra frame or when the
    /// chroma reference is another leaf.
    #[cold]
    #[inline(never)]
    fn lossless_chroma_reads_leaf_start(&self, leaf: &LeafBlock) -> bool {
        let reference = leaf.frontier.chroma_ref_geometry();
        let intra_frame = self
            .inter
            .as_ref()
            .is_some_and(|state| state.tile.is_intra_frame());
        intra_frame || leaf.frontier.r != reference.row() || leaf.frontier.c != reference.col()
    }

    /// Adds the residual of the planned inter leaf: `levels[i]` holds the
    /// row-major adjusted levels of `blocks[i]`, coded with its `tx_type`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned inter leaf.
    pub fn reconstruct_inter(
        &mut self,
        blocks: &[TransformBlock],
        levels: &[Vec<i32>],
    ) -> Result<()> {
        self.reconstruct_inter_with_eobs(blocks, levels, None)
    }

    pub(crate) fn reconstruct_inter_with_eobs(
        &mut self,
        blocks: &[TransformBlock],
        levels: &[Vec<i32>],
        known_eobs: Option<&[usize]>,
    ) -> Result<()> {
        let segment = usize::from(self.leaf_segment());
        let any_tcq = blocks.iter().any(|tx| self.uses_tcq(tx));
        let mut tcq_levels: Vec<Vec<i32>> = Vec::new();
        if any_tcq {
            tcq_levels.reserve(blocks.len());
            for (tx, levels) in blocks.iter().zip(levels) {
                tcq_levels.push(if !levels.is_empty() && self.uses_tcq(tx) {
                    self.decoder_quant(tx, levels)?.into_owned()
                } else {
                    Vec::new()
                });
            }
        }
        let state = self.inter.as_mut().ok_or(INTRA_FRAME)?;
        let planned = state.planned.as_mut().ok_or(NO_INTER_LEAF)?;
        planned.residual.clear();
        for (index, (tx, raw_levels)) in blocks.iter().zip(levels).enumerate() {
            let use_tcq = any_tcq && !tcq_levels[index].is_empty();
            let levels = if use_tcq {
                tcq_levels[index].as_slice()
            } else {
                raw_levels.as_slice()
            };
            let empty = levels.is_empty();
            let eob = if empty {
                0
            } else if !use_tcq && let Some(eob) = known_eobs.and_then(|e| e.get(index).copied()) {
                eob
            } else {
                super::coefficient_scan(tx)?
                    .iter()
                    .rposition(|&pos| levels.get(usize::from(pos)).is_some_and(|&l| l != 0))
                    .map_or(0, |last| last + 1)
            };
            let zero_slice;
            let dense = if empty {
                let (w, h) = super::tx_log2(tx.tx_size)?;
                zero_slice = &super::intra::ZERO_LEVELS[..1 << (w.min(5) + h.min(5))];
                zero_slice
            } else {
                levels
            };
            let tx_type = if eob == 0 { TxType::DctDct } else { tx.tx_type };
            planned
                .residual
                .push(
                    (tx.plane, tx.x, tx.y, tx.tx_size),
                    dense,
                    eob,
                    (tx_type as usize, use_tcq, self.tools.lossless),
                    tx.ist.syntax(true).filter(|_| eob > 0),
                )
                .map_err(rule("inter residual"))?;
        }
        if self.skip_pixel_recon {
            return Ok(());
        }
        let _quant = self.tools.quant_scopes(segment);
        state
            .tile
            .add_residual(
                self.backend,
                &planned.residual,
                planned.use_intrabc,
                &mut self.recon.workspace,
            )
            .map_err(rule("inter residual"))
    }

    /// Writes `skip_mode` (§ 5.20.5.9) and `is_inter` (§ 5.20.7.3) of `leaf`;
    /// an intra frame codes neither, an inter frame infers `is_inter = 1` for
    /// a skip-mode block and for a block whose chroma another block codes, and
    /// only a planned skip-mode leaf codes `skip_mode = 1`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when `leaf` cannot code the
    /// value, and [`EncoderSyntaxError::Rule`] for a symbol write failure.
    pub fn write_is_inter(
        &mut self,
        leaf: &LeafBlock,
        is_inter: bool,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let allowed = if is_inter {
            self.inter_allowed(leaf)
        } else {
            self.intra_allowed(leaf)
        };
        if !allowed {
            return Err(EncoderSyntaxError::Unsupported(
                "an is_inter value this block cannot code",
            ));
        }
        let (true, Some(inter)) = (self.inter_frame(), &self.inter) else {
            return Ok(());
        };
        let frontier = &leaf.frontier;
        if frontier.is_luma_part() || frontier.is_chroma_part() {
            return Ok(());
        }
        let skip_mode = is_inter
            && inter
                .planned
                .as_ref()
                .is_some_and(|planned| planned.motion.skip_mode());
        let seg_skip = self.leaf_segment_skip();
        let seg_globalmv = self.leaf_segment_globalmv();
        if seg_globalmv && !is_inter {
            return Err(EncoderSyntaxError::Unsupported(
                "intra leaf in SEG_LVL_GLOBALMV segment",
            ));
        }
        let contexts = inter.tile.contexts(frontier, false);
        let (_, reads_skip_mode) = inter.tile.reads_compound_syntax(frontier);
        if reads_skip_mode && !(seg_skip || seg_globalmv) {
            let ctx = contexts.skip_mode;
            self.put(
                symbols,
                TileCdfSelector::SkipMode { ctx },
                usize::from(skip_mode),
            )?;
        } else if skip_mode {
            return Err(EncoderSyntaxError::Unsupported("skip mode here"));
        }
        if skip_mode || seg_globalmv || frontier.shared_mixed_chroma_ref_forces_inter() {
            return Ok(());
        }
        let ctx = contexts.is_inter;
        self.put(
            symbols,
            TileCdfSelector::IsInter { ctx },
            usize::from(is_inter),
        )
    }

    /// Writes `skip_txfm` of the planned inter leaf `leaf` (§ 5.20.7.4).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned inter leaf or for a
    /// write failure.
    pub fn write_skip_txfm(
        &mut self,
        leaf: &LeafBlock,
        skip: bool,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if self.leaf_segment_skip() {
            if !skip {
                return Err(EncoderSyntaxError::Unsupported(
                    "non-skipped leaf in SEG_LVL_SKIP segment",
                ));
            }
            return Ok(());
        }
        let state = self.inter_ref()?;
        let skip_mode = state
            .planned
            .as_ref()
            .ok_or(NO_INTER_LEAF)?
            .motion
            .skip_mode();
        let ctx = state.tile.contexts(&leaf.frontier, skip_mode).skip;
        self.put(symbols, TileCdfSelector::Skip { ctx }, usize::from(skip))
    }

    /// `skip_segment_ref` (§ 5.20.7.10) of an inter frame; `None` on an intra
    /// frame.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub fn skip_segment_ref(&self) -> Option<usize> {
        self.inter
            .as_ref()
            .filter(|_| self.inter_frame())
            .map(|inter| inter.tile.skip_segment_ref())
    }

    /// Writes the mode syntax of the planned inter leaf `leaf`: `comp_mode`,
    /// the references, the mode, `jmvd_scale_mode` and the DRL indices
    /// (§ 5.20.7.6, § 5.20.7.11), or the skip-mode DRL index. Returns the
    /// motion vector differences the caller writes next, in coding order
    /// (§ 5.20.7.7, § 5.20.7.20).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned inter leaf.
    pub fn write_inter_modes(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<Vec<MotionVector>> {
        let state = self.inter_ref()?;
        let motion = state.planned.as_ref().ok_or(NO_INTER_LEAF)?.motion;
        self.put_mode_symbols(leaf, motion, symbols)?;
        Ok(motion.coded_mvds().to_vec())
    }

    pub(crate) fn write_inter_modes_and_mvds(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let state = self.inter_ref()?;
        let motion = state.planned.as_ref().ok_or(NO_INTER_LEAF)?.motion;
        self.put_mode_symbols(leaf, motion, symbols)?;
        let mvds = motion.coded_mvds();
        self.write_mvds(&mvds, symbols)
    }

    /// Prices into `symbols` the mode syntax and the motion vector difference
    /// that the single-reference `modes` code at `leaf`, as
    /// [`Self::write_inter_modes`] and [`Self::write_mvds`] write them for a
    /// planned leaf, then puts the CDFs back. The leaf is not planned. A
    /// `NEWMV` takes `base`, its [`SingleMvs::new_bases`] entry.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn price_single_modes(
        &mut self,
        leaf: &LeafBlock,
        (modes, base): (InterModes, MotionVector),
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let mark = self.journal.mark();
        let written = self.write_single_modes(leaf, (modes, base), symbols);
        self.journal.rollback(&mut self.cdfs, mark)?;
        written
    }

    fn write_single_modes(
        &mut self,
        leaf: &LeafBlock,
        (modes, base): (InterModes, MotionVector),
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let motion = EncoderMotion::Single(self.single_motion_over(leaf, modes, Some(base))?);
        self.write_motion_modes(leaf, motion, symbols)
    }

    /// Prices into `symbols` the mode syntax and the motion vector
    /// differences that `prediction` codes at `leaf`, as
    /// [`Self::write_inter_modes`] and [`Self::write_mvds`] write them for a
    /// planned leaf, then puts the CDFs back. The leaf is not planned.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a prediction `leaf` cannot code.
    pub fn price_inter_modes(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let mark = self.journal.mark();
        let written = self
            .motion(leaf, prediction)
            .and_then(|motion| self.write_motion_modes(leaf, motion, symbols));
        self.journal.rollback(&mut self.cdfs, mark)?;
        written
    }

    /// Sends the mode symbols of `motion` at `leaf` to `symbols`.
    fn put_mode_symbols(
        &mut self,
        leaf: &LeafBlock,
        motion: EncoderMotion,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if self.leaf_segment_forces_globalmv() {
            self.check_segment_forced_globalmv(motion)?;
            if let Some(selector) = self.inter_ref()?.tile.tip_mode_selector(&leaf.frontier) {
                self.put(symbols, selector, 0)?;
            }
            return Ok(());
        }
        let mut coded = core::mem::take(&mut self.mode_symbols);
        self.inter_ref()?
            .tile
            .mode_symbols(&leaf.frontier, motion, &mut coded)
            .map_err(rule("inter mode syntax"))?;
        for &(selector, value) in &coded {
            self.put(symbols, selector, usize::from(value))?;
        }
        self.mode_symbols = coded;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn check_segment_forced_globalmv(&self, motion: EncoderMotion) -> Result<()> {
        let skip_ref = i8::try_from(self.inter_ref()?.tile.skip_segment_ref())
            .map_err(|_| EncoderSyntaxError::Unsupported("skip_segment_ref"))?;
        match motion {
            EncoderMotion::Single(single)
                if single.mode == SINGLE_MODE_GLOBALMV
                    && single.ref_frame == skip_ref
                    && !single.tip
                    && single.bawp.is_none()
                    && single.interintra.is_none()
                    && !single.use_amvd
                    && single.mvd == MotionVector::default() =>
            {
                Ok(())
            }
            _ => Err(EncoderSyntaxError::Unsupported(
                "non-GLOBALMV mode in SEG_LVL_SKIP/SEG_LVL_GLOBALMV segment",
            )),
        }
    }

    fn write_motion_modes(
        &mut self,
        leaf: &LeafBlock,
        motion: EncoderMotion,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        self.put_mode_symbols(leaf, motion, symbols)?;
        let mvds = motion.coded_mvds();
        let coding = self
            .inter_ref()?
            .tile
            .mvd_coding(motion)
            .map_err(rule("motion vector difference"))?;
        super::mv::write_mvds((&mut self.cdfs, &mut self.journal), coding, &mvds, symbols)
    }

    /// Prices into `symbols` the `use_refinemv`, the compound type and the
    /// `interp_filter` that `prediction` codes at `leaf` (§ 5.20.7.17,
    /// § 5.20.7.16, § 5.20.7.6), or the warp
    /// deltas and `warp_inter_intra` of a warp block (§ 5.20.7.7,
    /// § 5.20.7.15), as [`Self::write_interp_filter`] writes them, then puts
    /// the CDFs back. A warp block reads no `interp_filter`.
    /// Returns whether the decoder reads `interp_filter`: a skip-mode block,
    /// a TIP block, a refined compound block, a large global block and a
    /// frame without `SWITCHABLE` filters read none.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a prediction `leaf` cannot code or a
    /// filter outside [`INTERP_FILTERS`].
    pub fn price_interp_filter(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        symbols: &mut impl SymbolSink,
    ) -> Result<bool> {
        let (refs, global, filter) = match prediction {
            InterPrediction::Single(modes) if modes.ref_frame == self.reference_count() => {
                return Ok(false);
            }
            InterPrediction::Single(modes) => (
                (modes.ref_frame, false),
                modes.mode == InterMode::Global,
                modes.filter,
            ),
            InterPrediction::Compound(_) => {
                return self.price_compound_tail(leaf, prediction, symbols);
            }
            InterPrediction::SkipMode { .. } => return Ok(false),
            InterPrediction::Warp(_) => {
                let motion = self.motion(leaf, prediction)?;
                let EncoderMotion::Warp(warp) = motion else {
                    return Err(NO_INTER_LEAF);
                };
                let tail = (self.inter_ref()?.tile)
                    .warp_tail_symbols(&leaf.frontier, warp)
                    .map_err(rule("warp syntax"))?;
                let mark = self.journal.mark();
                let written = tail.into_iter().try_for_each(|(selector, value)| {
                    self.put(symbols, selector, usize::from(value))
                });
                self.journal.rollback(&mut self.cdfs, mark)?;
                return written.map(|()| false);
            }
        };
        let ref_frame0 =
            i8::try_from(refs.0).map_err(|_| EncoderSyntaxError::Unsupported("reference index"))?;
        let selector = self.inter_ref()?.tile.interp_filter_selector(
            &leaf.frontier,
            (ref_frame0, refs.1),
            global,
        );
        let Some(selector) = selector else {
            return Ok(false);
        };
        let value = INTERP_FILTERS
            .iter()
            .position(|&f| f == filter)
            .ok_or(EncoderSyntaxError::Unsupported("interpolation filter"))?;
        let mark = self.journal.mark();
        let written = self.put(symbols, selector, value);
        self.journal.rollback(&mut self.cdfs, mark)?;
        written.map(|()| true)
    }

    /// Writes the `use_refinemv`, the compound type and the `interp_filter`
    /// of the planned inter leaf `leaf`, or the warp deltas and
    /// `warp_inter_intra` of a warp leaf, after its motion vector
    /// differences (§ 5.20.7.17, § 5.20.7.16, § 5.20.7.6,
    /// § 5.20.7.7, § 5.20.7.15); a leaf that reads none writes nothing.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned inter leaf or for a
    /// write failure.
    pub fn write_interp_filter(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let state = self.inter_ref()?;
        let motion = state.planned.as_ref().ok_or(NO_INTER_LEAF)?.motion;
        let refinemv = state
            .tile
            .refinemv_symbol(&leaf.frontier, motion)
            .map_err(rule("use_refinemv"))?;
        let (_, interp) = state
            .tile
            .interp_filter(&leaf.frontier, motion)
            .map_err(rule("interp_filter"))?;
        let compound_type = state
            .tile
            .compound_type_tail(&leaf.frontier, motion)
            .map_err(rule("compound type"))?;
        let tail = match motion {
            EncoderMotion::Warp(warp) => state
                .tile
                .warp_tail_symbols(&leaf.frontier, warp)
                .map_err(rule("warp syntax"))?,
            _ => Vec::new(),
        };
        let coded = refinemv
            .map(|(selector, value)| (Some(selector), value))
            .into_iter()
            .chain(compound_type)
            .chain(interp.map(|(selector, value)| (Some(selector), value)))
            .chain(
                tail.into_iter()
                    .map(|(selector, value)| (Some(selector), value)),
            );
        for element in coded {
            self.put_element(symbols, element)?;
        }
        Ok(())
    }

    /// Writes one `S()` symbol, or with no selector one `L(1)` literal.
    fn put_element(
        &mut self,
        symbols: &mut impl SymbolSink,
        (selector, value): (Option<TileCdfSelector>, u8),
    ) -> Result<()> {
        match selector {
            Some(selector) => self.put(symbols, selector, usize::from(value)),
            None => symbols
                .literal(u32::from(value), 1)
                .map_err(rule("symbol write")),
        }
    }

    /// [`Self::price_interp_filter`] of a compound `prediction`.
    fn price_compound_tail(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        symbols: &mut impl SymbolSink,
    ) -> Result<bool> {
        let motion = self.motion(leaf, prediction)?;
        let tile = &self.inter_ref()?.tile;
        let refinemv = tile
            .refinemv_symbol(&leaf.frontier, motion)
            .map_err(rule("use_refinemv"))?;
        let compound_type = tile
            .compound_type_tail(&leaf.frontier, motion)
            .map_err(rule("compound type"))?;
        let (_, interp) = tile
            .interp_filter(&leaf.frontier, motion)
            .map_err(rule("interp_filter"))?;
        let mut coded = refinemv
            .map(|(selector, value)| (Some(selector), value))
            .into_iter()
            .chain(compound_type)
            .chain(interp.map(|(selector, value)| (Some(selector), value)));
        let mark = self.journal.mark();
        let written = coded.try_for_each(|element| self.put_element(symbols, element));
        self.journal.rollback(&mut self.cdfs, mark)?;
        written.map(|()| interp.is_some())
    }

    /// Publishes the coded inter leaf `leaf` into the neighbour, motion and
    /// `BlockDecoded` state.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when the decoder resolves
    /// another motion vector than the plan.
    pub fn publish_inter_leaf(&mut self, leaf: &LeafBlock, skip: bool) -> Result<()> {
        let state = self.inter.as_mut().ok_or(INTRA_FRAME)?;
        let mut planned = state.planned.take().ok_or(NO_INTER_LEAF)?;
        if planned.leaf != *leaf {
            return Err(NO_INTER_LEAF);
        }
        planned.residual.clear();
        state.residual_cache = planned.residual;
        if skip {
            state
                .tile
                .reset_skip_contexts(&leaf.frontier, &mut self.coeff)
                .map_err(rule("coefficient contexts"))?;
        }
        let resolved = state
            .tile
            .publish(
                self.backend,
                &leaf.frontier,
                planned.motion,
                skip,
                &mut self.recon.workspace,
            )
            .map_err(rule("motion resolution"))?;
        if resolved != planned.mvs {
            return Err(EncoderSyntaxError::Unsupported(
                "a motion vector the decoder resolves differently",
            ));
        }
        self.publish_non_intra_modes(leaf)?;
        self.end_leaf_segment();
        Ok(())
    }

    /// Calls `read` with the reference plane view and the § 7.11.3.3
    /// parameters that predict the luma rectangle `(x, y, width, height)` from
    /// list reference `ref_frame` with `mv` and `filter`; `splot_recon`'s
    /// sub-pixel kernels take both.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] in an intra frame or for a missing reference.
    pub fn with_luma_subpel<R>(
        &self,
        ref_frame: usize,
        rect: (usize, usize, usize, usize),
        (mv, filter): (MotionVector, InterpolationFilter),
        read: impl FnOnce(&PlaneSlice<'_, u16>, &SubpelPredictParams) -> R,
    ) -> Result<R> {
        let ref_frame = i8::try_from(ref_frame)
            .map_err(|_| EncoderSyntaxError::Unsupported("reference index"))?;
        self.inter_ref()?
            .tile
            .with_luma_subpel(ref_frame, rect, (mv, filter), read)
            .map_err(rule("sub-pixel prediction"))
    }

    /// Publishes an intra leaf of an inter frame into the motion state.
    pub(super) fn publish_inter_neighbours(&mut self, leaf: &LeafBlock) {
        if let Some(inter) = &mut self.inter {
            inter.tile.publish_intra(&leaf.frontier);
        }
    }

    /// Whether the planned inter leaf is an IntraBC block.
    pub(super) fn leaf_uses_intrabc(&self) -> bool {
        self.inter
            .as_ref()
            .and_then(|inter| inter.planned.as_ref())
            .is_some_and(|planned| planned.use_intrabc)
    }

    /// Whether the planned leaf is an inter leaf.
    #[must_use]
    pub fn leaf_is_inter(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| inter.planned.is_some())
    }

    /// Drops the planned inter leaf.
    pub(super) fn clear_inter_plan(&mut self) {
        if let Some(inter) = &mut self.inter {
            inter.recycle_planned();
        }
    }

    /// Enters the superblock row of `row` before its first leaf.
    pub(super) fn enter_inter_superblock(&mut self, row: usize) {
        if let Some(inter) = &mut self.inter {
            inter.tile.enter_superblock(row);
        }
    }

    /// Saves the inter state of the luma rectangle `(x, y, width, height)`.
    pub(super) fn inter_snapshot(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        since: Option<&InterSnapshot>,
    ) -> InterSnapshot {
        self.inter.as_ref().map(|inter| {
            inter.tile.checkpoint(
                (y / 4, x / 4, w.div_ceil(4), h.div_ceil(4)),
                since.and_then(Option::as_ref),
            )
        })
    }

    /// Puts an [`Self::inter_snapshot`] back.
    pub(super) fn inter_restore(&mut self, snapshot: &InterSnapshot) {
        if let (Some(inter), Some(checkpoint)) = (&mut self.inter, snapshot) {
            inter.tile.rollback(checkpoint);
            inter.recycle_planned();
        }
    }

    /// The deblocking and restoration records of the planned inter leaf.
    pub(super) fn record_inter_filters(
        &self,
        leaf: &LeafBlock,
        skip: bool,
        records: (
            &mut Vec<splot_decode::codec_shared::filters::deblock::DeblockBlock>,
            &mut splot_decode::codec_shared::filters::deblock::ChromaDeblockRecords,
            &mut Vec<
                splot_decode::codec_shared::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord,
            >,
        ),
    ) -> Result<()> {
        let state = self.inter_ref()?;
        let planned = state.planned.as_ref().ok_or(NO_INTER_LEAF)?;
        let residual = (!skip && !planned.residual.is_empty()).then_some(&planned.residual);
        state
            .tile
            .record_filters(&leaf.frontier, (planned.motion, residual), records)
            .map_err(rule("filter records"))
    }

    /// Records deblocking and restoration facts of a § 5.20.5.2 BRU leaf.
    #[cold]
    #[inline(never)]
    pub(super) fn record_bru_filters(
        &self,
        leaf: &LeafBlock,
        records: (
            &mut Vec<splot_decode::codec_shared::filters::deblock::DeblockBlock>,
            &mut splot_decode::codec_shared::filters::deblock::ChromaDeblockRecords,
            &mut Vec<
                splot_decode::codec_shared::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord,
            >,
        ),
    ) -> Result<()> {
        let state = self.inter_ref()?;
        let ref_frame = state.tile.bru_ref().ok_or(EncoderSyntaxError::Unsupported(
            "bru_mode_info without use_bru",
        ))?;
        state
            .tile
            .record_filters(
                &leaf.frontier,
                (EncoderMotion::Bru { ref_frame }, None),
                records,
            )
            .map_err(rule("BRU filter records"))
    }

    pub(super) fn publish_non_intra_modes(&mut self, leaf: &LeafBlock) -> Result<()> {
        self.publish_leaf_modes(leaf, GeneralIntraLeafMode::no_luma_mode())
    }

    /// Publishes the leaf modes `mode` of the non-intra leaf `leaf`.
    pub(super) fn publish_leaf_modes(
        &mut self,
        leaf: &LeafBlock,
        mode: GeneralIntraLeafMode,
    ) -> Result<()> {
        splot_decode::codec_shared::tile_payload::partition_traversal::publish_intra_leaf_state::<!>(
            &self.frame,
            &leaf.call,
            &leaf.frontier,
            mode,
            leaf.call.b_size,
            &mut self.intra_facts,
            &mut self.mi_sizes,
        )
        .map_err(rule("leaf publication"))?;
        DecodedLeafPublication::new(leaf.call, leaf.call.b_size, self.sb_size4 - 1)
            .publish_block_decoded(&mut self.recon.block_decoded);
        Ok(())
    }

    /// The decoder's single-reference syntax of `modes` at `leaf`.
    pub(super) fn single_motion(
        &mut self,
        leaf: &LeafBlock,
        modes: InterModes,
    ) -> Result<EncoderSingleMotion> {
        self.single_motion_over(leaf, modes, None)
    }

    /// [`Self::single_motion`] whose `NEWMV` takes `base`, else the base the
    /// decoder resolves.
    fn single_motion_over(
        &mut self,
        leaf: &LeafBlock,
        modes: InterModes,
        base: Option<MotionVector>,
    ) -> Result<EncoderSingleMotion> {
        let tip = modes.ref_frame == self.reference_count();
        if tip && (modes.mode == InterMode::Global || !self.tip_allowed(leaf)?) {
            return Err(EncoderSyntaxError::Unsupported("TIP here"));
        }
        let ref_frame = if tip {
            TIP_REF_FRAME
        } else {
            i8::try_from(modes.ref_frame)
                .ok()
                .filter(|_| modes.ref_frame < self.reference_count())
                .ok_or(EncoderSyntaxError::Unsupported("reference index"))?
        };
        if modes.mode != InterMode::Global && modes.drl >= self.drl_count() {
            return Err(EncoderSyntaxError::Unsupported("RefMvIdx"));
        }
        let mode = match modes.mode {
            InterMode::Near => SINGLE_MODE_NEARMV,
            InterMode::Global => SINGLE_MODE_GLOBALMV,
            InterMode::New => SINGLE_MODE_NEWMV,
        };
        let mut motion = EncoderSingleMotion {
            ref_frame,
            mode,
            ref_mv_idx: if mode == SINGLE_MODE_GLOBALMV {
                0
            } else {
                modes.drl
            },
            mvd: MotionVector::default(),
            interp: modes.filter,
            precision: modes.precision.filter(|_| mode == SINGLE_MODE_NEWMV),
            use_amvd: modes.amvd && mode == SINGLE_MODE_NEWMV,
            tip,
            interintra: modes.interintra.map(interintra_prediction).transpose()?,
            bawp: None,
        };
        if mode == SINGLE_MODE_NEWMV {
            let step = self.newmv_step(&modes);
            let base = match base {
                Some(base) => base,
                None => self
                    .inter_state()?
                    .tile
                    .motion_vector(&leaf.frontier, motion)
                    .map_err(rule("motion vector"))?,
            };
            let mvd = MotionVector {
                row: modes.mv.row - base.row,
                col: modes.mv.col - base.col,
            };
            let amvd = |d: i32| d == 0 || AMVD_STEPS.contains(&d.abs());
            let on_lattice = if modes.amvd {
                amvd(mvd.row) && amvd(mvd.col)
            } else {
                mvd.row % step == 0 && mvd.col % step == 0
            };
            if !on_lattice {
                return Err(EncoderSyntaxError::Unsupported(
                    "a NEWMV vector off the precision lattice",
                ));
            }
            motion.mvd = mvd;
        }
        if let Some(bawp) = modes.bawp {
            let tile = &mut self.inter_state()?.tile;
            if !tile
                .bawp_conformant(&leaf.frontier, motion, bawp.chroma)
                .map_err(rule("BAWP"))?
            {
                return Err(EncoderSyntaxError::Unsupported(
                    "a BAWP template outside the reference",
                ));
            }
            motion.bawp = Some(bawp);
        }
        Ok(motion)
    }

    pub(crate) fn inter_frame(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| !inter.tile.is_intra_frame())
    }

    /// Takes the planned IntraBC leaf `leaf` and returns its block vector
    /// and `morph_pred`.
    pub(super) fn take_planned_intrabc(
        &mut self,
        leaf: &LeafBlock,
    ) -> Result<(MotionVector, bool)> {
        let state = self.inter_state()?;
        match state.planned.take() {
            Some(mut planned) if planned.use_intrabc && planned.leaf == *leaf => {
                planned.residual.clear();
                state.residual_cache = planned.residual;
                Ok((planned.mvs[0], planned.morph))
            }
            _ => Err(NO_INTER_LEAF),
        }
    }

    pub(super) fn inter_ref(&self) -> Result<&InterLeafState> {
        self.inter.as_ref().ok_or(INTRA_FRAME)
    }

    pub(super) fn inter_state(&mut self) -> Result<&mut InterLeafState> {
        self.inter.as_mut().ok_or(INTRA_FRAME)
    }
}

const INTRA_FRAME: EncoderSyntaxError =
    EncoderSyntaxError::Unsupported("inter syntax in an intra frame");
/// The luma transform size of the lossless inter or FSC `leaf` (§ 5.20.6.1):
/// `TX_4X4` (index 0), or with `lossless_tx_size` the size of
/// `find_tx_size(Min(32, width), Min(32, height))`.
pub(super) fn lossless_luma_tx_size(leaf: &LeafBlock, lossless_tx_size: bool) -> Result<usize> {
    if !lossless_tx_size {
        return Ok(0);
    }
    if leaf.frontier.b_size.index() == 0 {
        return Err(EncoderSyntaxError::Unsupported(
            "lossless_tx_size of a 4x4 leaf",
        ));
    }
    Ok(
        splot_decode::codec_shared::tile_payload::general_intra_block::lossless_max_tx_size(
            leaf.frontier.b_size,
        ),
    )
}

/// The units of `blocks` that start in the `(width, height)` luma frame of
/// `subsampling`, in the raster order of the decoder's lossless parse:
/// luma units of size `luma` (IDTX unless `TX_4X4`, § 5.20.8.2) and chroma
/// 4x4 units (§ 5.20.6.1, § 5.20.7.29), each `DCT_DCT` until it is coded.
fn lossless_units(
    blocks: &[TransformBlock],
    (width, height): (usize, usize),
    (sub_x, sub_y): (bool, bool),
    luma: usize,
) -> Result<Vec<TransformBlock>> {
    let mut units = Vec::new();
    for block in blocks {
        let (log2_w, log2_h) = super::tx_log2(block.tx_size)?;
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let (sx, sy, tx_size) = if block.plane > 0 {
            (sub_x, sub_y, 0)
        } else {
            (false, false, luma)
        };
        let (unit_w, unit_h) = super::tx_log2(tx_size)?;
        let tx_type = if tx_size == 0 {
            TxType::DctDct
        } else {
            TxType::Idtx
        };
        for y in (block.y..block.y + h).step_by(1 << unit_h) {
            for x in (block.x..block.x + w).step_by(1 << unit_w) {
                if x < width >> u8::from(sx) && y < height >> u8::from(sy) {
                    units.push(TransformBlock {
                        x,
                        y,
                        tx_size,
                        fills_block: block.fills_block && block.tx_size == tx_size,
                        tx_type,
                        ..*block
                    });
                }
            }
        }
    }
    Ok(units)
}

const NO_INTER_LEAF: EncoderSyntaxError = EncoderSyntaxError::Unsupported("no planned inter leaf");
