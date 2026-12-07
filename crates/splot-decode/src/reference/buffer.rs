// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Minimal-tier AV2 § 7.23 reference-frame buffer state.
//!
//! The buffer tracks decoded-frame indices plus the per-slot metadata consumed by
//! the next inter frame's `InterReferenceState`.
//!
//! Feature tracking: `DECODE-INTER-MULTIREF-RUNTIME`.

use splot_core::headers::frame::{
    FrameSize, GlobalMotionRef, RESTRICTED_ORDER_HINT, SavedGlobalMotionOrderHints,
    SavedGlobalMotionParams, SlotFrameFilterTaps, WienerNsFrameFilterBank,
};
use splot_core::headers::sequence::MAX_REF_FRAMES;
use splot_core::tile::InlineVec;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_recon::{DecodedFrameInfo, ReconSample, ReferenceFrameStore, ReferenceSlot};
use std::sync::Arc;

use crate::error::{DecodeReferenceStateError, Result};
use crate::pipeline::PipelineFrame;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::frame_tasks::SplitSample;
use crate::pipeline::inflight::RefFrameSlot;
use crate::prediction::inter::{InterReferenceState, ReferenceMetadata};
use crate::{ReferencePicture, ReferenceSlotState, ReferenceSnapshot};

const NO_LR_FRAME_FILTER_TAPS: SlotFrameFilterTaps = [InlineVec::empty(InlineVec::empty(0)); 3];

#[derive(Clone, Debug)]
struct Slot {
    valid: bool,
    order_hint: u32,
    order_hint_lsb: u32,
    implicit_output_frame: bool,
    immediate_output_frame: bool,
    width: u32,
    height: u32,
    base_q_idx: u32,
    counter: u32,
    delta_q_u_ac: i32,
    delta_q_v_ac: i32,
    is_inter: bool,
    is_intra_frame: bool,
    num_total_refs: u32,
    saved_order_hints: SavedGlobalMotionOrderHints,
    saved_gm_params: SavedGlobalMotionParams,
    lr_frame_filter_class_counts: [u8; 3],
    frame_index: Option<usize>,
    long_term_id: Option<u32>,
    embedded_layer_id: EmbeddedLayerId,
    temporal_layer_id: TemporalLayerId,
    output_done: bool,
}

impl Slot {
    const EMPTY: Self = Self {
        valid: false,
        order_hint: 0,
        order_hint_lsb: 0,
        implicit_output_frame: false,
        immediate_output_frame: false,
        width: 0,
        height: 0,
        base_q_idx: 0,
        counter: 0,
        delta_q_u_ac: 0,
        delta_q_v_ac: 0,
        is_inter: false,
        is_intra_frame: false,
        num_total_refs: 0,
        saved_order_hints: [0; 7],
        saved_gm_params: [GlobalMotionRef::identity().gm_params; 7],
        lr_frame_filter_class_counts: [0; 3],
        frame_index: None,
        long_term_id: None,
        embedded_layer_id: EmbeddedLayerId::from_bits(0),
        temporal_layer_id: TemporalLayerId::BASE,
        output_done: false,
    };

    pub(crate) const fn temporal_layer_id(&self) -> TemporalLayerId {
        self.temporal_layer_id
    }

    fn refresh(
        &mut self,
        frame_index: usize,
        update: &FrameRefUpdate<'_>,
        valid: bool,
        counter: u32,
    ) {
        *self = Self {
            valid,
            order_hint: update.order_hint,
            order_hint_lsb: update.order_hint_lsb,
            implicit_output_frame: update.implicit_output_frame,
            immediate_output_frame: update.immediate_output_frame,
            width: update.width,
            height: update.height,
            base_q_idx: update.base_q_idx,
            counter,
            delta_q_u_ac: update.delta_q_u_ac,
            delta_q_v_ac: update.delta_q_v_ac,
            is_inter: update.is_inter,
            is_intra_frame: update.is_intra_frame,
            num_total_refs: update.num_total_refs,
            saved_order_hints: update.saved_order_hints,
            saved_gm_params: update.saved_gm_params,
            lr_frame_filter_class_counts: update.lr_frame_filter_class_counts,
            frame_index: Some(frame_index),
            long_term_id: update.long_term_id,
            embedded_layer_id: update.embedded_layer_id,
            temporal_layer_id: update.temporal_layer_id,
            output_done: false,
        };
    }
}

#[derive(Clone, Debug)]
pub struct FrameRefUpdate<'a> {
    pub(crate) refresh_frame_flags: u32,
    pub(crate) order_hint: u32,
    pub(crate) order_hint_lsb: u32,
    pub(crate) implicit_output_frame: bool,
    pub(crate) immediate_output_frame: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) base_q_idx: u32,
    pub(crate) delta_q_u_ac: i32,
    pub(crate) delta_q_v_ac: i32,
    pub(crate) is_inter: bool,
    /// `RefFrameType` is `KEY_FRAME` or `INTRA_ONLY_FRAME` (§ 7.9).
    pub(crate) is_intra_frame: bool,
    pub(crate) num_total_refs: u32,
    pub(crate) saved_order_hints: SavedGlobalMotionOrderHints,
    pub(crate) saved_gm_params: SavedGlobalMotionParams,
    pub(crate) lr_frame_filter_class_counts: [u8; 3],
    pub(crate) lr_banks: [Option<&'a WienerNsFrameFilterBank>; 3],
    pub(crate) long_term_id: Option<u32>,
    pub(crate) embedded_layer_id: EmbeddedLayerId,
    pub(crate) temporal_layer_id: TemporalLayerId,
}

#[derive(Clone, Copy, Debug)]
struct OpenLoopState {
    refresh_frame_flags: u32,
    co_vcl_refresh_frame_flags: u32,
}

pub struct RuntimeReferenceBuffer {
    slots: Vec<Slot>,
    /// Shared with every frame's metadata snapshot, and copied only when a
    /// refresh changes a slot while a snapshot is held: the table is tens of
    /// kilobytes, and a snapshot is moved through many stack frames. `None`
    /// until a frame saves a frame-level filter.
    lr_frame_filter_taps: Option<Arc<[SlotFrameFilterTaps]>>,
    /// Earlier tables, reused once no snapshot holds them.
    lr_frame_filter_spares: Vec<Arc<[SlotFrameFilterTaps]>>,
    frame_counter: u32,
    started: bool,
    open_loop: Option<OpenLoopState>,
    /// § 5.18.1 `AllowedFrames` of the frame being prepared; `None` is `-1`.
    allowed_frames: Option<u32>,
}

impl RuntimeReferenceBuffer {
    pub fn new(num_ref_frames: usize) -> Result<Self> {
        ReferenceFrameStore::<()>::with_capacity(num_ref_frames)?;
        Ok(Self {
            slots: vec![Slot::EMPTY; num_ref_frames],
            lr_frame_filter_taps: None,
            lr_frame_filter_spares: Vec::new(),
            frame_counter: 0,
            started: false,
            open_loop: None,
            allowed_frames: None,
        })
    }

    pub(crate) fn snapshot(&self, frames: &FrameStore) -> ReferenceSnapshot {
        let slots = self
            .slots
            .iter()
            .map(|slot| match (slot.valid, slot.frame_index) {
                (false, None) => ReferenceSlotState::Empty,
                (false, Some(_)) => ReferenceSlotState::Invalid,
                (true, index) => match index.and_then(|index| frames.get(index)) {
                    Some(frame) => ReferenceSlotState::Retained(ReferencePicture {
                        provenance: frame.provenance,
                        embedded_layer_id: slot.embedded_layer_id,
                        temporal_layer_id: slot.temporal_layer_id,
                        frame_size: FrameSize::new(slot.width, slot.height),
                        long_term_id: slot.long_term_id,
                        restricted_order_hint: slot.order_hint == RESTRICTED_ORDER_HINT,
                    }),
                    None => ReferenceSlotState::Unavailable,
                },
            })
            .collect();
        ReferenceSnapshot { slots }
    }

    pub(crate) fn allowed_input_slots(&self) -> Option<u32> {
        self.allowed_frames
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn prepare_for_frame(&mut self, obu_type: ObuType, first_picture_in_tu: bool) {
        if obu_type == ObuType::ClosedLoopKey {
            self.open_loop = None;
        } else if first_picture_in_tu && obu_type.is_regular_frame() {
            self.finish_open_loop();
        }
        self.allowed_frames = self
            .open_loop
            .as_ref()
            .filter(|_| !first_picture_in_tu && is_regular_non_olk(obu_type))
            .map(|open_loop| open_loop.refresh_frame_flags | open_loop.co_vcl_refresh_frame_flags);
    }

    pub fn note_frame(
        &mut self,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        update: &FrameRefUpdate<'_>,
    ) {
        if obu_type == ObuType::OpenLoopKey {
            self.open_loop = Some(OpenLoopState {
                refresh_frame_flags: update.refresh_frame_flags,
                co_vcl_refresh_frame_flags: 0,
            });
        } else if !first_picture_in_tu
            && is_regular_non_olk(obu_type)
            && let Some(open_loop) = self.open_loop.as_mut()
        {
            open_loop.co_vcl_refresh_frame_flags |= update.refresh_frame_flags;
        }
    }

    fn finish_open_loop(&mut self) {
        let Some(open_loop) = self.open_loop.take() else {
            return;
        };
        let refreshed = open_loop.refresh_frame_flags | open_loop.co_vcl_refresh_frame_flags;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let retained_by_refresh = (refreshed >> index) & 1 != 0;
            if !retained_by_refresh && slot.long_term_id.is_none() {
                slot.valid = false;
            }
        }
    }

    pub fn update(
        &mut self,
        frame_index: usize,
        update: &FrameRefUpdate<'_>,
        is_key_or_switch: bool,
    ) {
        self.advance_frame_counter();
        let mut first = true;
        let slot_count = self.slots.len();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if (update.refresh_frame_flags >> i) & 1 == 0 {
                continue;
            }
            let valid = !is_key_or_switch || first;
            first = false;
            slot.refresh(frame_index, update, valid, self.frame_counter);
            let saved = self
                .lr_frame_filter_taps
                .as_deref()
                .and_then(|taps| taps.get(i));
            let changed = saved
                .unwrap_or(&NO_LR_FRAME_FILTER_TAPS)
                .iter()
                .zip(update.lr_banks)
                .any(|(saved, bank)| match bank {
                    Some(bank) => saved
                        .iter()
                        .ne(bank.classes.iter().map(|class| &class.coeffs)),
                    None => !saved.is_empty(),
                });
            if changed {
                set_lr_frame_filter_taps(
                    &mut self.lr_frame_filter_taps,
                    &mut self.lr_frame_filter_spares,
                    slot_count,
                    i,
                    update,
                );
            }
        }
    }

    pub fn note_show_existing(&mut self) {
        self.advance_frame_counter();
    }

    pub fn invalidate_all(&mut self) {
        for slot in &mut self.slots {
            slot.valid = false;
            slot.long_term_id = None;
        }
        self.open_loop = None;
        self.allowed_frames = None;
    }

    fn advance_frame_counter(&mut self) {
        if self.started {
            self.frame_counter = self.frame_counter.wrapping_add(1);
        }
        self.started = true;
    }

    pub fn restrict_references_for_switch(
        &mut self,
        current_layer: EmbeddedLayerId,
        presence: splot_core::headers::sequence::MLayerPresenceMap,
    ) -> Vec<usize> {
        let mut restricted = Vec::new();
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if presence.is_present(current_layer, slot.embedded_layer_id) {
                slot.order_hint = RESTRICTED_ORDER_HINT;
                restricted.push(index);
            }
        }
        restricted
    }

    pub(crate) fn retains_hidden_long_term_reference(
        &self,
        long_term_id: u32,
        frame_index: usize,
    ) -> bool {
        self.slots.iter().any(|slot| {
            slot.valid
                && slot.long_term_id == Some(long_term_id)
                && slot.frame_index == Some(frame_index)
                && !slot.immediate_output_frame
                && !slot.implicit_output_frame
        })
    }

    /// Out of line, so a caller's frame holds only the built state.
    #[inline(never)]
    pub(crate) fn state<T: SplitSample>(
        &self,
        frames: &FrameStore,
    ) -> Result<InterReferenceState<T>> {
        self.state_from(|slot, frame_index| {
            if frame_index >= frames.len() {
                return Err(DecodeReferenceStateError::FrameIndexOutOfRange {
                    slot,
                    frame_index,
                    frame_count: frames.len(),
                }
                .into());
            }
            let frame = frames
                .get(frame_index)
                .ok_or(DecodeReferenceStateError::MissingFrame { slot })?;
            Ok((T::slot(frame)?, Some(frame)))
        })
    }

    /// [`Self::state`] over `u16` frames returned by `lookup(slot, frame_index)`.
    pub fn state_from_u16<'a>(
        &self,
        lookup: &mut dyn FnMut(
            usize,
            usize,
        ) -> Result<(RefFrameSlot<u16>, Option<&'a PipelineFrame>)>,
    ) -> Result<InterReferenceState<u16>> {
        self.state_from(lookup)
    }

    /// [`Self::state`] over frames that `lookup(slot, frame_index)` returns.
    fn state_from<'a, T: ReconSample>(
        &self,
        mut lookup: impl FnMut(usize, usize) -> Result<(RefFrameSlot<T>, Option<&'a PipelineFrame>)>,
    ) -> Result<InterReferenceState<T>> {
        let num = self.slots.len();
        let mut state = InterReferenceState::with_slot_count(num)?;
        state
            .lr_frame_filter_taps
            .clone_from(&self.lr_frame_filter_taps);
        state.allowed_frames = self.allowed_frames;
        for (i, slot) in self.slots.iter().enumerate() {
            if !slot.valid {
                state.push_slot(slot, None);
                continue;
            }
            let frame_index = slot
                .frame_index
                .ok_or(DecodeReferenceStateError::MissingFrame { slot: i })?;
            let (reference_frame, frame) = lookup(i, frame_index)?;
            let reference_slot = ReferenceSlot::new(i)?;
            ensure_slot_matches_frame(i, slot, frame_index, reference_frame.info())?;
            state.push_slot(slot, frame);
            state.put(reference_slot, reference_frame)?;
        }
        Ok(state)
    }

    pub fn retains(&self, frame_index: usize) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.valid && slot.frame_index == Some(frame_index))
    }

    pub fn frame_index_for_slot(&self, slot: u32) -> Result<usize> {
        let slot_index = usize::try_from(slot).unwrap_or(usize::MAX);
        if slot_index >= self.slots.len() {
            return Err(DecodeReferenceStateError::SlotOutOfRange {
                slot: slot_index,
                slot_count: self.slots.len(),
            }
            .into());
        }
        let slot = &self.slots[slot_index];
        if !slot.valid {
            return Err(DecodeReferenceStateError::MissingFrame { slot: slot_index }.into());
        }
        slot.frame_index
            .ok_or_else(|| DecodeReferenceStateError::MissingFrame { slot: slot_index }.into())
    }

    pub fn mark_sef_derive_output(&mut self, slot: u32, source_already_output: bool) -> Result<()> {
        let slot_index = usize::try_from(slot).unwrap_or(usize::MAX);
        let slot_count = self.slots.len();
        let stored =
            self.slots
                .get_mut(slot_index)
                .ok_or(DecodeReferenceStateError::SlotOutOfRange {
                    slot: slot_index,
                    slot_count,
                })?;
        if !stored.valid {
            return Err(DecodeReferenceStateError::MissingFrame { slot: slot_index }.into());
        }
        if source_already_output
            || stored.output_done
            || stored.implicit_output_frame
            || stored.immediate_output_frame
        {
            return Err(DecodeReferenceStateError::ShowExistingFrameIneligible {
                slot: slot_index,
            }
            .into());
        }
        stored.output_done = true;
        Ok(())
    }
}

#[cold]
#[inline(never)]
fn set_lr_frame_filter_taps(
    table: &mut Option<Arc<[SlotFrameFilterTaps]>>,
    spares: &mut Vec<Arc<[SlotFrameFilterTaps]>>,
    slot_count: usize,
    slot: usize,
    update: &FrameRefUpdate<'_>,
) {
    let table = table
        .get_or_insert_with(|| core::iter::repeat_n(NO_LR_FRAME_FILTER_TAPS, slot_count).collect());
    if Arc::get_mut(table).is_none() {
        let free = spares
            .iter()
            .position(|spare| Arc::strong_count(spare) == 1 && spare.len() == table.len());
        let fresh = match free.map(|index| spares.swap_remove(index)) {
            Some(mut spare) => {
                if let Some(taps) = Arc::get_mut(&mut spare) {
                    taps.copy_from_slice(table);
                }
                spare
            }
            None => Arc::from(&**table),
        };
        spares.push(core::mem::replace(table, fresh));
    }
    if let Some(taps) = Arc::get_mut(table).and_then(|taps| taps.get_mut(slot)) {
        for (plane, bank) in taps.iter_mut().zip(update.lr_banks) {
            plane.truncate(0);
            if let Some(bank) = bank {
                plane.extend_within(bank.classes.iter().map(|class| class.coeffs));
            }
        }
    }
}

fn is_regular_non_olk(obu_type: ObuType) -> bool {
    obu_type.is_regular_frame() && obu_type != ObuType::OpenLoopKey
}

fn ensure_slot_matches_frame(
    slot_index: usize,
    slot: &Slot,
    frame_index: usize,
    info: DecodedFrameInfo,
) -> core::result::Result<(), DecodeReferenceStateError> {
    let size = info.coded_luma_size();
    let expected_width = slot.width;
    let expected_height = slot.height;
    let actual_width = size.width();
    let actual_height = size.height();
    if u32::try_from(actual_width) != Ok(expected_width)
        || u32::try_from(actual_height) != Ok(expected_height)
    {
        return Err(DecodeReferenceStateError::FrameSizeMismatch {
            slot: slot_index,
            frame_index,
            expected_width,
            expected_height,
            actual_width,
            actual_height,
        });
    }
    Ok(())
}

/// One entry per reference slot.
///
/// A sequence header signals at most [`MAX_REF_FRAMES`] slots, so every one of
/// these lists is fixed and the reference metadata a frame reads costs no
/// allocation of its own.
pub type RefSlots<T> = splot_core::tile::InlineVec<T, MAX_REF_FRAMES>;

impl ReferenceMetadata {
    fn push_slot(&mut self, slot: &Slot, frame: Option<&PipelineFrame>) {
        self.ref_valid.push(slot.valid);
        self.ref_order_hint.push(slot.order_hint);
        self.ref_order_hint_lsbs.push(slot.order_hint_lsb);
        self.ref_implicit_output_frame
            .push(slot.implicit_output_frame);
        self.ref_immediate_output_frame
            .push(slot.immediate_output_frame);
        self.ref_frame_width.push(slot.width);
        self.ref_frame_height.push(slot.height);
        self.ref_base_q_idx.push(slot.base_q_idx);
        self.ref_counter.push(slot.counter);
        self.ref_chroma_ac_deltas
            .push([slot.delta_q_u_ac, slot.delta_q_v_ac]);
        self.ref_is_inter.push(slot.is_inter);
        self.ref_is_intra_frame.push(slot.is_intra_frame);
        self.ref_long_term_id.push(slot.long_term_id);
        self.ref_tlayer_id.push(slot.temporal_layer_id().get());
        self.ref_mlayer_id.push(slot.embedded_layer_id.get());
        self.ref_num_total_refs.push(slot.num_total_refs);
        self.saved_global_motion_order_hints
            .push(slot.saved_order_hints);
        self.saved_global_motion_params.push(slot.saved_gm_params);
        self.lr_frame_filter_class_counts
            .push(slot.lr_frame_filter_class_counts);
        self.ref_frame_cdfs
            .push(frame.map(|frame| frame.frame_cdfs.clone()));
        self.ref_ccso_headers
            .push(frame.and_then(|frame| frame.ccso_header.clone()));
        self.ref_ccso_unit_grids
            .push(frame.map(|frame| frame.ccso_grid.clone()));
        self.ref_segment_ids
            .push(frame.map(|frame| frame.segment_ids.clone()));
        self.ref_motion_fields
            .push(frame.map(|frame| frame.motion_field.clone()));
    }
}

#[cfg(test)]
#[path = "buffer_tests.rs"]
mod tests;
