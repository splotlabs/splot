// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference-frame state integration and deferred frame updates.

use splot_core::headers::frame::{SavedGlobalMotionOrderHints, SavedGlobalMotionParams};
use splot_core::headers::sequence::MAX_REF_FRAMES;

use super::*;

#[derive(Debug, Clone, Default)]
pub(super) struct ReferenceStateTracker {
    layers: [Option<Box<ReferenceHeaderState>>; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameRefUpdate {
    ClkReset {
        num_ref_frames: usize,
        refresh_frame_flags: u32,
        facts: RefSlotFacts,
        saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    },
    Refresh {
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: RefSlotFacts,
        saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    },
    SefNoUpdate,
    PoisonAll,
}

impl ReferenceStateTracker {
    pub(super) fn apply(&mut self, xlayer: ExtendedLayerId, update: &FrameRefUpdate) {
        let layer = self.layers[usize::from(xlayer.get())].get_or_insert_default();
        match *update {
            FrameRefUpdate::ClkReset {
                num_ref_frames,
                refresh_frame_flags,
                facts,
                saved_gm,
            } => {
                layer.clk_reset(num_ref_frames);
                layer.apply_refresh(refresh_frame_flags, true, facts);
                layer.set_saved_gm(refresh_frame_flags, true, saved_gm.0, saved_gm.1);
            }
            FrameRefUpdate::Refresh {
                refresh_frame_flags,
                is_key_or_switch,
                facts,
                saved_gm,
            } => {
                layer.apply_refresh(refresh_frame_flags, is_key_or_switch, facts);
                layer.set_saved_gm(
                    refresh_frame_flags,
                    is_key_or_switch,
                    saved_gm.0,
                    saved_gm.1,
                );
            }
            FrameRefUpdate::SefNoUpdate => {}
            FrameRefUpdate::PoisonAll => layer.poison_all(),
        }
    }

    pub(super) fn prepare_for_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.prepare_for_frame(obu_type, first_picture_in_tu);
        }
    }

    pub(super) fn note_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        refresh_frame_flags: u32,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.note_open_loop_frame(mlayer, obu_type, first_picture_in_tu, refresh_frame_flags);
        }
    }

    pub(super) fn slot(&self, xlayer: ExtendedLayerId, idx: usize) -> RefSlotState {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .map_or(RefSlotState::Unknown, |layer| layer.slot(idx))
    }

    pub(super) fn layer_slots(&self, xlayer: ExtendedLayerId) -> &[RefSlotState] {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .map_or(&[], |layer| layer.slots.as_slice())
    }

    #[expect(clippy::option_option)]
    pub(super) fn slot_long_term_id(
        &self,
        xlayer: ExtendedLayerId,
        idx: usize,
    ) -> Option<Option<u32>> {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .and_then(|layer| layer.slot_long_term_id(idx))
    }

    pub(super) fn known_for(&self, xlayer: ExtendedLayerId) -> Option<&ReferenceHeaderState> {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .filter(|layer| !layer.has_unknown_active_slots())
    }
}

fn slot_facts(
    order_hints: (Option<u32>, Option<u32>),
    dimensions: (Option<u32>, Option<u32>),
    base_q_idx: Option<u32>,
    quantizer_deltas: (Option<i32>, Option<i32>),
    output_flags: (Option<bool>, Option<bool>),
    frame_type: Option<FrameType>,
    long_term_id: Option<i32>,
) -> Option<RefSlotFacts> {
    Some(RefSlotFacts {
        order_hint: order_hints.0?,
        order_hint_lsb: order_hints.1?,
        width: dimensions.0?,
        height: dimensions.1?,
        base_q_idx: base_q_idx?,
        delta_q_u_ac: quantizer_deltas.0?,
        delta_q_v_ac: quantizer_deltas.1?,
        implicit_output_frame: output_flags.0?,
        immediate_output_frame: output_flags.1?,
        frame_type: frame_type?,
        long_term_id: long_term_id.and_then(|id| u32::try_from(id).ok()),
        lr_frame_filter_class_counts: [0; 3],
        mlayer_id: 0,
        tlayer_id: 0,
        num_total_refs: IDENTITY_GLOBAL_MOTION.0,
    })
}

impl ValidatorContext {
    /// Maintains the § 7.23 reference-frame buffer state for a frame-bearing `obu`.
    ///
    /// § 7.23 runs at `decode_frame_wrapup`, the final step of decoding a frame, after the
    /// frame is decoded. To keep later frames' reference checks consistent with that
    /// ordering, each frame's § 7.23 update is *deferred* in [`Self::pending_ref_update`]
    /// and committed at the next frame's coded-frame boundary (or the end-of-bitstream
    /// flush). The segmenter's `boundary` is the coded-frame-unit authority:
    ///
    /// - [`FrameBoundary::OpensNewUnit`]: this OBU opens a NEW coded frame. The previous
    ///   frame is complete, so commit its pending update first (its decode finished),
    ///   then run this frame's reference checks against the post-update buffer, then
    ///   record this frame's own pending update.
    /// - [`FrameBoundary::ContinuesUnit`]: a non-first tile group of the same coded
    ///   frame. The frame's update was already derived from its first tile group; nothing
    ///   to do (no double-update, no premature commit).
    /// - [`FrameBoundary::Ambiguous`]: an unreadable frame delimiter — the OBU may open a
    ///   new coded frame or continue one. Commit any pending update (the prior frame is
    ///   done either way) and poison all slots: an ambiguous boundary makes this frame's
    ///   refresh effect on the buffer unknowable (the Unknown invariant).
    ///
    /// A `None` boundary is a global frame-bearing OBU (the segmenter ignores globals);
    /// such an OBU is invalid (diagnosed elsewhere) and not part of any coded frame unit,
    /// so it neither commits nor produces a reference-state update.
    pub(super) fn observe_reference_state(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
        report: &mut ValidationReport,
    ) {
        let Some(boundary) = boundary else {
            return;
        };
        match boundary {
            FrameBoundary::ContinuesUnit => {}
            FrameBoundary::OpensNewUnit => {
                self.commit_pending_ref_update();
                self.reference_state.prepare_for_frame(
                    obu.header.extended_layer_id,
                    obu.header.obu_type,
                    first_picture_in_tu,
                );
                self.reference_state_checks(obu, core, report);
                let update = self.derive_ref_update(obu, core);
                self.pending_ref_update = Some((obu.header, first_picture_in_tu, update));
            }
            FrameBoundary::Ambiguous => {
                self.commit_pending_ref_update();
                self.pending_ref_update =
                    Some((obu.header, first_picture_in_tu, FrameRefUpdate::PoisonAll));
            }
        }
    }

    /// Commits the deferred § 7.23 update (if any) into the reference-state tracker. Used
    /// at each frame boundary that closes the previous coded frame and at the
    /// end-of-bitstream flush (the final frame has no following delimiter).
    pub(super) fn commit_pending_ref_update(&mut self) {
        if let Some((header, first_picture_in_tu, update)) = self.pending_ref_update.take() {
            self.reference_state
                .apply(header.extended_layer_id, &update);
            if let FrameRefUpdate::Refresh {
                refresh_frame_flags,
                ..
            } = update
            {
                self.reference_state.note_frame(
                    header.extended_layer_id,
                    header.embedded_layer_id,
                    header.obu_type,
                    first_picture_in_tu,
                    refresh_frame_flags,
                );
            }
        }
    }

    /// Derives the grounded § 7.23 [`FrameRefUpdate`] for a frame-bearing `obu` from its
    /// parsed core, poisoning when the frame's § 7.23 effect on the buffer cannot
    /// be grounded.
    ///
    /// Only a frame whose `frame_header_info()` parse **completed** stages a § 7.23 update;
    /// everything else poisons all slots. Completion is what establishes the frame's
    /// decodability and the trustworthiness of its slot facts: a parse that stopped past the
    /// prefix ([`FrameHeaderParseStatus::UnsupportedUntilFeature`] or any truncated /
    /// coverage stop) may have read its `refresh_frame_flags` / dims correctly
    /// *or* mis-positioned them, and its decodability is unestablished, so the downstream
    /// slot facts could be wrong both ways. Recording a normal § 7.23 [`Refresh`] from such a
    /// frame would assert facts about the buffer the validator has not earned; the sound
    /// treatment is to poison (mask known is not enough — see the
    /// [`FrameRefUpdate::PoisonAll`] contract). The grounded completed statuses are
    /// [`FrameHeaderParseStatus::IntraHeaderComplete`] (an intra header read in full),
    /// [`FrameHeaderParseStatus::InterHeaderComplete`] (an inter or TIP-output header), and
    /// [`FrameHeaderParseStatus::ShowExistingFrameComplete`] (a SEF read in full).
    ///
    /// - A completed show-existing-frame sets `refresh_frame_flags = 0` (§ 5.18.2 :4180), so
    ///   it updates no slot ([`FrameRefUpdate::SefNoUpdate`]).
    /// - A completed CLK that starts a new CVS (`OBU_CLOSED_LOOP_KEY && FirstPictureInTU`)
    ///   resets `RefValid[i] = 0` over `0..NumRefFrames` (§ 5.18.2 :4449-4455) then applies
    ///   its own refresh ([`FrameRefUpdate::ClkReset`]).
    /// - Any other **completed** frame whose `refresh_frame_flags`, `frame_type`, dims, and
    ///   order hint all parsed applies the § 7.23 update with the key/switch `first` rule.
    /// - Otherwise (the core did not resolve, an incomplete / unsupported / truncated parse,
    ///   or any missing fact) the frame's effect on the buffer is unestablished, so poison all
    ///   ([`FrameRefUpdate::PoisonAll`]).
    pub(super) fn derive_ref_update(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
    ) -> FrameRefUpdate {
        let Some(core) = core else {
            return FrameRefUpdate::PoisonAll;
        };

        if !matches!(
            core.status,
            FrameHeaderParseStatus::IntraHeaderComplete
                | FrameHeaderParseStatus::InterHeaderComplete
                | FrameHeaderParseStatus::ShowExistingFrameComplete
        ) {
            return FrameRefUpdate::PoisonAll;
        }

        if core.show_existing_frame == Some(true) {
            return FrameRefUpdate::SefNoUpdate;
        }

        let (Some(refresh_frame_flags), Some(frame_type)) =
            (core.refresh_frame_flags, core.frame_type)
        else {
            return FrameRefUpdate::PoisonAll;
        };
        let quantizer = core
            .quantization_params
            .map(|quant| (quant.base_q_idx, quant.delta_q_u_ac, quant.delta_q_v_ac))
            .or_else(|| {
                infer_tip_output_quantizer(
                    core,
                    obu.header.extended_layer_id,
                    &self.reference_state,
                )
            });
        let Some(mut facts) = slot_facts(
            (core.order_hint, core.order_hint_lsb),
            (
                core.frame_size.map(|size| size.width),
                core.frame_size.map(|size| size.height),
            ),
            quantizer.map(|values| values.0),
            (
                quantizer.map(|values| values.1),
                quantizer.map(|values| values.2),
            ),
            (core.implicit_output_frame, core.immediate_output_frame),
            core.frame_type,
            core.long_term_id,
        ) else {
            return FrameRefUpdate::PoisonAll;
        };
        let (num_total_refs, saved_order_hints, saved_gm_params) = core.saved_global_motion_state();
        facts.num_total_refs = num_total_refs;
        let saved_gm = (saved_order_hints, saved_gm_params);
        facts.mlayer_id = obu.header.embedded_layer_id.get();
        facts.tlayer_id = obu.header.temporal_layer_id.get();

        if let Some(lr) = core.lr_params.as_ref() {
            for (plane, params) in lr.planes.iter().enumerate() {
                if params.frame_filters_on {
                    facts.lr_frame_filter_class_counts[plane] =
                        params.num_filter_classes.unwrap_or(1);
                }
            }
        }

        if core.starts_cvs && obu.header.obu_type == ObuType::ClosedLoopKey {
            let num_ref_frames = self.active_sequence_by_xlayer
                [usize::from(obu.header.extended_layer_id.get())]
            .and_then(|seq_id| {
                self.hls
                    .sequence_header(obu.header.extended_layer_id, seq_id)
            })
            .and_then(|seq| seq.inter.as_ref())
            .map_or(MAX_REF_FRAMES, |inter| usize::from(inter.num_ref_frames));
            return FrameRefUpdate::ClkReset {
                num_ref_frames,
                refresh_frame_flags,
                facts,
                saved_gm,
            };
        }

        FrameRefUpdate::Refresh {
            refresh_frame_flags,
            is_key_or_switch: is_key_or_switch(frame_type),
            facts,
            saved_gm,
        }
    }

    /// Emits the reference-state-gated frame-header diagnostics that the modeled § 7.23
    /// buffer makes locally decidable (AV2 § 6.17.2).
    ///
    /// Currently: a show-existing-frame whose `frame_to_show_map_idx` names a slot the
    /// modeled buffer **proves** invalid (`RefValid == 0`); an inter frame whose
    /// explicit-reference-map `ref_frame_idx[i]` names a proven-invalid slot; and a RAS
    /// frame whose explicit-map `ref_frame_idx[i]` selects a slot whose modeled
    /// `RefLongTermId` is not in the RAS frame's own `ref_long_term_id` list
    /// (`long_term_id_in_use(...) == 0`, § 6.17.2 mirror :4615-4616). A *poisoned* (Unknown)
    /// slot drops to silence in all three — the buffer cannot prove a violation there (the
    /// Unknown invariant). The check runs only when the frame's core resolved against its
    /// active sequence header (the parsed indices are trustworthy).
    pub(super) fn reference_state_checks(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        report: &mut ValidationReport,
    ) {
        let Some(core) = core else {
            return;
        };
        if core.show_existing_frame == Some(true)
            && let Some(idx) = core.frame_to_show_map_idx
            && self
                .reference_state
                .slot(obu.header.extended_layer_id, idx as usize)
                == RefSlotState::Invalid
        {
            report.push(frame_header_error(
                "frame-header/show-existing-frame-invalid-slot",
                "6.17.2",
                obu,
                format!(
                    "show-existing-frame references reference slot frame_to_show_map_idx {idx}, \
                     but the §7.23 reference-frame buffer state proves RefValid[{idx}] == 0 \
                     (the slot was invalidated by a CLK reset and not refreshed since)"
                ),
            ));
        }

        if let Some(inter) = core.inter.as_ref() {
            for &idx in &inter.ref_frame_idx {
                if self
                    .reference_state
                    .slot(obu.header.extended_layer_id, idx as usize)
                    == RefSlotState::Invalid
                {
                    report.push(frame_header_error(
                        "frame-header/ref-frame-idx-invalid-slot",
                        "6.17.2",
                        obu,
                        format!(
                            "inter frame ref_frame_idx names reference slot {idx}, but the §7.23 \
                             reference-frame buffer state proves RefValid[{idx}] == 0 (the slot \
                             was invalidated by a CLK reset and not refreshed since)"
                        ),
                    ));
                    break;
                }
            }
        }

        if let Some(inter) = core.inter.as_ref()
            && let Some(size) = core.frame_size
        {
            for &idx in &inter.ref_frame_idx {
                let RefSlotState::Valid(facts) = self
                    .reference_state
                    .slot(obu.header.extended_layer_id, idx as usize)
                else {
                    continue;
                };
                let two_width = size.width.saturating_mul(2);
                let two_height = size.height.saturating_mul(2);
                let max_width = facts.width.saturating_mul(16);
                let max_height = facts.height.saturating_mul(16);
                let violation = if two_width < facts.width {
                    Some(format!(
                        "2*FrameWidth ({two_width}) < RefFrameWidth[{idx}] ({}) — an inter frame \
                         may upscale a reference by at most 2x in width",
                        facts.width
                    ))
                } else if two_height < facts.height {
                    Some(format!(
                        "2*FrameHeight ({two_height}) < RefFrameHeight[{idx}] ({}) — an inter \
                         frame may upscale a reference by at most 2x in height",
                        facts.height
                    ))
                } else if size.width > max_width {
                    Some(format!(
                        "FrameWidth ({}) > 16*RefFrameWidth[{idx}] ({max_width}) — an inter frame \
                         may downscale a reference by at most 16x in width",
                        size.width
                    ))
                } else if size.height > max_height {
                    Some(format!(
                        "FrameHeight ({}) > 16*RefFrameHeight[{idx}] ({max_height}) — an inter \
                         frame may downscale a reference by at most 16x in height",
                        size.height
                    ))
                } else {
                    None
                };
                if let Some(detail) = violation {
                    report.push(frame_header_error(
                        "frame-header/ref-frame-scale-ratio",
                        "6.17.2",
                        obu,
                        format!(
                            "inter frame reference scaling is out of range: {detail} (§6.17.2 \
                             requires every ref_frame_idx[i] reference to satisfy \
                             FrameWidth/16 <= RefFrameWidth <= 2*FrameWidth and likewise for \
                             height, once the frame size is determined)"
                        ),
                    ));
                    break;
                }
            }
        }

        if let Some(inter) = core.inter.as_ref()
            && inter.use_bru == Some(true)
            && let Some(size) = core.frame_size
            && let Some(bru_ref) = inter.bru_ref
            && let Some(&idx) = inter.ref_frame_idx.get(bru_ref as usize)
            && let RefSlotState::Valid(facts) = self
                .reference_state
                .slot(obu.header.extended_layer_id, idx as usize)
            && (facts.width != size.width || facts.height != size.height)
        {
            report.push(frame_header_error(
                "frame-header/bru-ref-frame-size-mismatch",
                "6.17.2",
                obu,
                format!(
                    "use_bru == 1 backward-reference-update frame size {}x{} does not match its \
                     bru_ref reference (ref_frame_idx[bru_ref={bru_ref}] -> slot {idx}) dimensions \
                     {}x{} (§6.17.2 requires RefFrameWidth/RefFrameHeight[ref_frame_idx[bru_ref]] \
                     == FrameWidth/FrameHeight — a BRU frame must match the reference it updates)",
                    size.width, size.height, facts.width, facts.height
                ),
            ));
        }

        if let Some(inter) = core.inter.as_ref()
            && inter.use_bru == Some(true)
            && let Some(refresh_frame_flags) = inter.refresh_frame_flags
            && let Some(bru_ref) = inter.bru_ref
            && let Some(&idx) = inter.ref_frame_idx.get(bru_ref as usize)
            && idx < u32::BITS
            && (refresh_frame_flags & (1u32 << idx)) == 0
        {
            report.push(frame_header_error(
                "frame-header/bru-ref-refresh-flag-unset",
                "6.17.2",
                obu,
                format!(
                    "use_bru == 1 backward-reference-update frame does not refresh its bru_ref \
                     reference: refresh_frame_flags {refresh_frame_flags:#x} has the \
                     ref_frame_idx[bru_ref={bru_ref}] = slot {idx} bit clear (§6.17.2 requires \
                     refresh_frame_flags & (1 << ref_frame_idx[bru_ref]) != 0 — a BRU frame must \
                     refresh the reference it updates)"
                ),
            ));
        }

        if obu.header.obu_type == ObuType::RasFrame
            && let Some(inter) = core.inter.as_ref()
        {
            for &idx in &inter.ref_frame_idx {
                let Some(slot_long_term_id) = self
                    .reference_state
                    .slot_long_term_id(obu.header.extended_layer_id, idx as usize)
                else {
                    continue;
                };
                let in_use =
                    slot_long_term_id.is_some_and(|id| core.ref_long_term_ids.contains(&id));
                if !in_use {
                    let slot_desc = match slot_long_term_id {
                        Some(id) => format!("RefLongTermId {id}"),
                        None => "RefLongTermId -1 (not a long-term reference frame)".to_owned(),
                    };
                    report.push(frame_header_error(
                        "frame-header/ras-ref-long-term-id-not-in-use",
                        "6.17.2",
                        obu,
                        format!(
                            "OBU_RAS_FRAME ref_frame_idx selects reference slot {idx} whose \
                             modeled {slot_desc} is not in the frame's ref_long_term_id list \
                             {:?} (§6.17.2: long_term_id_in_use(RefLongTermId[ref_frame_idx[i]]) \
                             must equal 1 — a RAS frame may reference only long-term frames it \
                             lists)",
                            core.ref_long_term_ids
                        ),
                    ));
                    break;
                }
            }
        }

        if let Some(inter) = core.inter.as_ref()
            && inter
                .tip_frame_mode
                .is_some_and(|mode| mode != TipFrameMode::Disabled)
            && let Some([(past_slot, past), (future_slot, future)]) = tip_reference_pair(
                core,
                inter,
                obu.header.extended_layer_id,
                &self.reference_state,
            )
            && !past.is_motion_field_eligible_by_frame_type()
            && !future.is_motion_field_eligible_by_frame_type()
        {
            report.push(frame_header_error(
                "frame-header/tip-ref-pair-ineligible-frame-type",
                "7.9",
                obu,
                format!(
                    "TIP frame has no inter-eligible reference in its ClosestPast (slot \
                     {past_slot}, {}) / ClosestFuture (slot {future_slot}, {}) pair (§7.9 / \
                     §7.10.1 requires is_ref_motion_field_eligible_by_frame_type for at least one \
                     of the two — neither KEY_FRAME nor INTRA_ONLY_FRAME)",
                    past.frame_type.label(),
                    future.frame_type.label(),
                ),
            ));
        }
    }
}

/// Selects the § 7.9.1 TIP `(ClosestPast, ClosestFuture)` reference pair
/// `(past_slot, past_facts), (future_slot, future_facts)` from `inter.ref_frame_idx`.
///
/// Returns `None` when `OrderHint` is absent, when any referenced slot is not proven
/// valid (`SlotState::Valid`, preserving the Unknown invariant), or when the reference
/// set has neither a past+future pair nor at least two past references.
fn tip_reference_pair<'a>(
    core: &FrameHeaderCore,
    inter: &InterControl,
    xlayer: ExtendedLayerId,
    reference_state: &'a ReferenceStateTracker,
) -> Option<[(u32, &'a RefSlotFacts); 2]> {
    use splot_core::headers::frame::{REFS_PER_FRAME, ReferenceOrder, ReferenceOrderEntry};
    use splot_core::tile::InlineVec;

    let current = i32::try_from(core.order_hint?).ok()?;
    let slots = reference_state.layer_slots(xlayer);
    let facts = |index: usize| slots.get(index).and_then(RefSlotState::facts);
    let mut refs = InlineVec::<ReferenceOrderEntry, REFS_PER_FRAME>::default();
    for &slot in &inter.ref_frame_idx {
        let index = slot as usize;
        let hint = facts(index)?.order_hint;
        if hint != RESTRICTED_ORDER_HINT {
            refs.push(ReferenceOrderEntry::new(index, hint)?)?;
        }
    }
    let [past, future] = ReferenceOrder::new(&mut refs, current).tip_pair()?;
    Some([
        (past.index as u32, facts(past.index)?),
        (future.index as u32, facts(future.index)?),
    ])
}

/// Infers `base_q_idx`, `DeltaQUAc`, and `DeltaQVAc` for a TIP-as-output frame when
/// `enable_tip_explicit_qp == 0`
/// (AV2 v1.0.0 § 5.18.2, mirror :5105-5112). The reference list indices follow the
/// closest-past/closest-future selection of § 7.8; when no future reference exists, the
/// second-closest past reference is used by the motion-field-estimation process (§ 7.9.1).
fn infer_tip_output_quantizer(
    core: &FrameHeaderCore,
    xlayer: ExtendedLayerId,
    reference_state: &ReferenceStateTracker,
) -> Option<(u32, i32, i32)> {
    let inter = core.inter.as_ref()?;
    if inter.tip_frame_mode != Some(TipFrameMode::AsOutput) {
        return None;
    }

    let [(_, past), (_, future)] = tip_reference_pair(core, inter, xlayer, reference_state)?;
    Some((
        u32::try_from((u64::from(past.base_q_idx) + u64::from(future.base_q_idx) + 1) >> 1).ok()?,
        ((i64::from(past.delta_q_u_ac) + i64::from(future.delta_q_u_ac) + 1) >> 1)
            .try_into()
            .ok()?,
        ((i64::from(past.delta_q_v_ac) + i64::from(future.delta_q_v_ac) + 1) >> 1)
            .try_into()
            .ok()?,
    ))
}
