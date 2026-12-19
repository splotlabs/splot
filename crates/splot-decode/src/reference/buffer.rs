// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Minimal-tier AV2 § 7.23 reference-frame buffer state.

use splot_core::headers::frame::{
    FrameSize, IDENTITY_GLOBAL_MOTION, RESTRICTED_ORDER_HINT, RefSlotFacts, ReferenceHeaderState,
    SavedGlobalMotionOrderHints, SavedGlobalMotionParams, SlotFrameFilterTaps,
    WienerNsFrameFilterBank,
};
use splot_core::headers::sequence::{MAX_REF_FRAMES, MLayerPresenceMap};
use splot_core::tile::InlineVec;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_recon::{DecodedFrameInfo, ReconSample, ReferenceFrameStore, ReferenceSlot};
use std::sync::Arc;

use crate::error::{DecodeReferenceStateError as E, Result};
use crate::pipeline::PipelineFrame;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::frame_tasks::SplitSample;
use crate::pipeline::inflight::RefFrameSlot;
use crate::prediction::inter::{InterReferenceState, ReferenceMetadata};
use crate::{ReferencePicture, ReferenceSlotState, ReferenceSnapshot};

const NO_LR_FRAME_FILTER_TAPS: SlotFrameFilterTaps = [InlineVec::empty(InlineVec::empty(0)); 3];
type SavedMotion = [(SavedGlobalMotionOrderHints, SavedGlobalMotionParams); MAX_REF_FRAMES];
/// One entry per reference slot (`<= MAX_REF_FRAMES`).
pub type RefSlots<T> = InlineVec<T, MAX_REF_FRAMES>;

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) { $b; } def_fns! { $($r)* } };
}
pub_structs! {
    #[derive(Clone, Debug)]
    pub struct FrameRefUpdate<'a> {
        pub(crate) refresh_frame_flags: u32, pub(crate) facts: RefSlotFacts,
        pub(crate) saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
        pub(crate) lr_banks: [Option<&'a WienerNsFrameFilterBank>; 3],
    }
    #[derive(Clone)]
    pub struct RuntimeReferenceBuffer {
        motion_spare: Option<Arc<SavedMotion>>, header: ReferenceHeaderState,
        frame_index: [Option<usize>; MAX_REF_FRAMES], output_done: [bool; MAX_REF_FRAMES],
        lr_frame_filter_spares: Vec<Arc<[SlotFrameFilterTaps]>>,
    }
}
impl RuntimeReferenceBuffer {
    def_fns! {
        pub fn new(num_ref_frames: usize) -> Result<Self> => {
            ReferenceFrameStore::<()>::with_capacity(num_ref_frames)?;
            Ok(Self { header: ReferenceHeaderState::empty(num_ref_frames), motion_spare: None, frame_index: [None; MAX_REF_FRAMES], output_done: [false; MAX_REF_FRAMES], lr_frame_filter_spares: Vec::new() })
        };
        pub(crate) fn restart(&mut self, mut next: Self) => {
            next.motion_spare = self.header.saved_gm.take().or_else(|| self.motion_spare.take());
            if self.len() == next.len() {
                next.lr_frame_filter_spares = core::mem::take(&mut self.lr_frame_filter_spares);
                if let Some(taps) = self.header.lr_frame_filter_taps.take() { next.lr_frame_filter_spares.push(taps); }
            }
            *self = next;
        };
        pub(crate) fn snapshot(&self, frames: &FrameStore) -> ReferenceSnapshot => {
            let slots = (0..self.len()).map(|idx| match (self.header.valid_facts(idx), self.frame_index[idx]) {
                (None, None) => ReferenceSlotState::Empty,
                (None, Some(_)) => ReferenceSlotState::Invalid,
                (Some(facts), fi) => match fi.and_then(|pos| frames.get(pos)) {
                    Some(frame) => ReferenceSlotState::Retained(ReferencePicture {
                        provenance: frame.provenance,
                        embedded_layer_id: EmbeddedLayerId::from_bits(facts.mlayer_id),
                        temporal_layer_id: TemporalLayerId::from_bits(facts.tlayer_id),
                        frame_size: FrameSize::new(facts.width, facts.height),
                        long_term_id: facts.long_term_id,
                        restricted_order_hint: facts.order_hint == RESTRICTED_ORDER_HINT,
                    }),
                    None => ReferenceSlotState::Unavailable,
                },
            }).collect();
            ReferenceSnapshot { slots }
        };
        pub(crate) fn allowed_input_slots(&self) -> Option<u32> => self.header.allowed_frames;
        pub(crate) fn len(&self) -> usize => self.header.active_len();
        pub fn prepare_for_frame(&mut self, obu_type: ObuType, first_picture_in_tu: bool) => self.header.prepare_for_frame(obu_type, first_picture_in_tu);
        pub fn note_frame(&mut self, obu_type: ObuType, first_in_tu: bool, u: &FrameRefUpdate<'_>) => self.header.note_open_loop_frame(EmbeddedLayerId::from_bits(u.facts.mlayer_id), obu_type, first_in_tu, u.refresh_frame_flags);
        pub fn update(&mut self, frame_index: usize, u: &FrameRefUpdate<'_>, is_key_or_switch: bool) => {
            let count = self.len();
            self.header.apply_refresh(u.refresh_frame_flags, is_key_or_switch, u.facts);
            let id_gm = (IDENTITY_GLOBAL_MOTION.1, IDENTITY_GLOBAL_MOTION.2);
            if self.motion_spare.is_some() && u.saved_gm != id_gm && let Some(mut spare) = self.motion_spare.take() && let Some(table) = Arc::get_mut(&mut spare) {
                table.fill(id_gm); self.header.saved_gm = Some(spare);
            }
            self.header.set_saved_gm(u.refresh_frame_flags, is_key_or_switch, u.saved_gm.0, u.saved_gm.1);
            for slot in 0..count {
                if (u.refresh_frame_flags >> slot) & 1 == 0 { continue; }
                self.frame_index[slot] = Some(frame_index);
                self.output_done[slot] = false;
                let saved = self.header.lr_filter_taps(slot).unwrap_or(&NO_LR_FRAME_FILTER_TAPS);
                let changed = saved.iter().zip(u.lr_banks).any(|(cur, bank)| match bank { Some(bnk) => cur.iter().ne(bnk.classes.iter().map(|cls| &cls.coeffs)), None => !cur.is_empty() });
                if changed { set_lr_frame_filter_taps(&mut self.header.lr_frame_filter_taps, &mut self.lr_frame_filter_spares, count, slot, u); }
            }
        };
        pub fn note_show_existing(&mut self) => self.header.advance_counter();
        pub fn invalidate_all(&mut self) => self.header.invalidate_all();
        pub fn restrict_references_for_switch(&mut self, current_layer: EmbeddedLayerId, presence: MLayerPresenceMap) -> Vec<usize> => {
            let mask = self.header.restrict_for_switch(current_layer, presence);
            (0..self.len()).filter(|&idx| (mask >> idx) & 1 != 0).collect()
        };
        pub(crate) fn retains_hidden_long_term_reference(&self, lt_id: u32, frame_index: usize) -> bool => (0..self.len()).any(|idx| self.frame_index[idx] == Some(frame_index) && self.header.valid_facts(idx).is_some_and(|facts| facts.long_term_id == Some(lt_id) && !facts.immediate_output_frame && !facts.implicit_output_frame));
        #[inline(never)]
        pub(crate) fn state[T: SplitSample](&self, frames: &FrameStore) -> Result<InterReferenceState<T>> => {
            self.state_from(|slot, frame_index| {
                if frame_index >= frames.len() { return Err(E::FrameIndexOutOfRange { slot, frame_index, frame_count: frames.len() }.into()); }
                let frame = frames.get(frame_index).ok_or(E::MissingFrame { slot })?;
                Ok((T::slot(frame)?, Some(frame)))
            })
        };
        /// [`Self::state`] over frames returned by `lookup(slot, frame_index)`.
        pub fn state_from['a, T: ReconSample](&self, mut lookup: impl FnMut(usize, usize) -> Result<(RefFrameSlot<T>, Option<&'a PipelineFrame>)>) -> Result<InterReferenceState<T>> => {
            let num = self.len();
            let mut state = InterReferenceState::with_slot_count(num)?;
            state.header_state = self.header.clone();
            for slot in 0..num {
                let Some(facts) = self.header.valid_facts(slot) else { state.push_runtime_handles(slot, None)?; continue; };
                let frame_index = self.frame_index[slot].ok_or(E::MissingFrame { slot })?;
                let (ref_frame, frame) = lookup(slot, frame_index)?;
                ensure_slot_matches_frame(slot, facts, frame_index, ref_frame.info())?;
                state.push_runtime_handles(slot, frame)?;
                state.put(ReferenceSlot::new(slot)?, ref_frame)?;
            }
            Ok(state)
        };
        pub fn retains(&self, frame_index: usize) -> bool => (0..self.len()).any(|idx| self.header.is_valid(idx) && self.frame_index[idx] == Some(frame_index));
        fn checked_slot(&self, slot: u32) -> Result<usize> => {
            let idx = usize::try_from(slot).unwrap_or(usize::MAX);
            if idx >= self.len() { return Err(E::SlotOutOfRange { slot: idx, slot_count: self.len() }.into()); }
            Ok(idx)
        };
        pub fn frame_index_for_slot(&self, slot: u32) -> Result<usize> => {
            let idx = self.checked_slot(slot)?;
            if !self.header.is_valid(idx) { return Err(E::MissingFrame { slot: idx }.into()); }
            self.frame_index[idx].ok_or_else(|| E::MissingFrame { slot: idx }.into())
        };
        pub fn mark_sef_derive_output(&mut self, slot: u32, source_already_output: bool) -> Result<()> => {
            let idx = self.checked_slot(slot)?;
            let Some(facts) = self.header.valid_facts(idx) else { return Err(E::MissingFrame { slot: idx }.into()); };
            if source_already_output || self.output_done[idx] || facts.implicit_output_frame || facts.immediate_output_frame {
                return Err(E::ShowExistingFrameIneligible { slot: idx }.into());
            }
            self.output_done[idx] = true;
            Ok(())
        };
    }
}
def_fns! {
    #[cold] #[inline(never)]
    fn set_lr_frame_filter_taps(table: &mut Option<Arc<[SlotFrameFilterTaps]>>, spares: &mut Vec<Arc<[SlotFrameFilterTaps]>>, slot_count: usize, slot: usize, update: &FrameRefUpdate<'_>) => {
        if table.as_mut().and_then(Arc::get_mut).is_none() {
            let free = spares.iter_mut().enumerate().find_map(|(index, spare)| {
                let taps = Arc::get_mut(spare).filter(|cur| cur.len() == slot_count)?;
                match table.as_deref() { Some(old) => taps.copy_from_slice(old), None => taps.fill(NO_LR_FRAME_FILTER_TAPS) }
                Some(index)
            });
            let fresh = match (free, table.as_deref()) {
                (Some(idx), _) => spares.swap_remove(idx),
                (None, Some(old)) => Arc::from(old),
                (None, None) => core::iter::repeat_n(NO_LR_FRAME_FILTER_TAPS, slot_count).collect(),
            };
            if let Some(prev) = table.replace(fresh) { spares.push(prev); }
        }
        if let Some(taps) = table.as_mut().and_then(Arc::get_mut).and_then(|cur| cur.get_mut(slot)) {
            for (plane, bank) in taps.iter_mut().zip(update.lr_banks) {
                plane.truncate(0);
                if let Some(bank) = bank { plane.extend_within(bank.classes.iter().map(|cls| cls.coeffs)); }
            }
        }
    };
    fn ensure_slot_matches_frame(slot: usize, facts: &RefSlotFacts, frame_index: usize, info: DecodedFrameInfo) -> core::result::Result<(), E> => {
        let size = info.coded_luma_size();
        let (actual_width, actual_height) = (size.width(), size.height());
        if u32::try_from(actual_width) != Ok(facts.width) || u32::try_from(actual_height) != Ok(facts.height) {
            return Err(E::FrameSizeMismatch { slot, frame_index, expected_width: facts.width, expected_height: facts.height, actual_width, actual_height });
        }
        Ok(())
    };
}
impl ReferenceMetadata {
    def_fns! {
        fn push_runtime_handles(&mut self, slot: usize, frame: Option<&PipelineFrame>) -> core::result::Result<(), E> => {
            let full = || E::SlotOutOfRange { slot, slot_count: MAX_REF_FRAMES };
            self.ref_frame_cdfs.push(frame.map(|fr| fr.frame_cdfs.clone())).ok_or_else(full)?;
            self.ref_ccso_headers.push(frame.and_then(|fr| fr.ccso_header.clone())).ok_or_else(full)?;
            self.ref_ccso_unit_grids.push(frame.map(|fr| fr.ccso_grid.clone())).ok_or_else(full)?;
            self.ref_segment_ids.push(frame.map(|fr| fr.segment_ids.clone())).ok_or_else(full)?;
            self.ref_motion_fields.push(frame.map(|fr| fr.motion_field.clone())).ok_or_else(full)
        };
    }
}
#[cfg(test)]
#[path = "buffer_tests.rs"]
mod tests;
