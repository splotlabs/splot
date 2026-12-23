// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical per-extended-layer AV2 § 7.23 reference-frame header state.

use super::get_ref_frames::{RESTRICTED_ORDER_HINT, ReferenceOrder, ReferenceOrderEntry};
use super::global_motion::{
    GlobalMotionRef, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
use super::info::{FrameHeaderCore, FrameType};
use super::inter::TipFrameMode;
use super::restoration::{CCSO_LUMA_SIZE_LOG2, LrParams, SlotFrameFilterTaps};
use crate::headers::sequence::{
    MAX_NUM_MLAYERS, MAX_REF_FRAMES, MLayerPresenceMap, SequenceHeader,
};
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use std::sync::Arc;
/// Identity global-motion state for a frame with no references (§ 7.23).
pub const IDENTITY_GLOBAL_MOTION: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams) = (
    [0; REFS_PER_FRAME],
    [GlobalMotionRef::identity().gm_params; REFS_PER_FRAME],
);
pub_structs! {
    /// Modeled § 7.23 header facts stored in one valid reference slot.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(
        missing_docs,
        reason = "the other fields are the values that § 7.23 saves for each reference frame"
    )]
    pub struct RefSlotFacts {
        /// `RefOrderHint`; [`RESTRICTED_ORDER_HINT`] after a restricted switch frame.
        pub order_hint: u32,
        /// `RefOrderHintLsbs`.
        pub order_hint_lsb: u32,
        pub width: u32, pub height: u32, pub base_q_idx: u32, pub delta_q_u_ac: i32,
        pub delta_q_v_ac: i32, pub implicit_output_frame: bool, pub immediate_output_frame: bool,
        pub frame_type: FrameType,
        /// `RefLongTermId`; `None` for no ID.
        pub long_term_id: Option<u32>,
        /// Classes with saved Wiener filters for Y, U and V; 0 for no filter.
        pub lr_frame_filter_class_counts: [u8; 3],
        /// `SavedCcsoPlanes` for Y, U and V.
        pub ccso_planes: [bool; 3],
        /// `SavedCcsoLumaSizeLog2`; `None` for a frame without `tile_info()`.
        pub ccso_luma_size_log2: Option<u32>,
        pub mlayer_id: u8, pub tlayer_id: u8, pub num_total_refs: u32,
    }
    /// Canonical per-extended-layer § 7.23 reference-frame header state.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ReferenceHeaderState {
        /// State of each slot; those from `num_ref_frames` up are not used.
        pub slots: [RefSlotState; MAX_REF_FRAMES],
        /// `RefCounter`: equal for slots that the same frame refreshed.
        pub counters: [u32; MAX_REF_FRAMES],
        /// Counter value for the next frame.
        pub next_counter: u32,
        /// `NumRefFrames`: number of slots that the sequence uses.
        pub num_ref_frames: u8,
        /// Slots that an open-loop key frame and its temporal unit refreshed, for each embedded layer.
        pub open_loop_refresh: Option<[u32; MAX_NUM_MLAYERS]>,
        /// `allowedFrames`: slots that the frame can refer to; `None` for all.
        pub allowed_frames: Option<u32>,
        /// Saved Wiener filters of each slot; `None` when no slot has any.
        pub lr_frame_filter_taps: Option<Arc<[SlotFrameFilterTaps]>>,
        /// `SavedOrderHints` and `SavedGmParams` of each slot; `None` when all are the identity.
        pub saved_gm: Option<Arc<[(SavedGlobalMotionOrderHints, SavedGlobalMotionParams); MAX_REF_FRAMES]>>,
    }
}
pub_enums! {
    /// One reference-frame slot's modeled § 7.23 validity and facts.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RefSlotState {
        /// The contents are not known, for example because the stream started later.
        Unknown,
        /// The slot has no reference frame: `RefValid` is 0.
        Invalid,
        /// The slot has a reference frame with these values.
        Valid(RefSlotFacts),
    }
}
impl RefSlotFacts {
    /// Constructs minimal valid slot facts for `width x height` at `order_hint`.
    pub const fn minimal(width: u32, height: u32, order_hint: u32) -> Self {
        Self {
            order_hint,
            order_hint_lsb: order_hint,
            width,
            height,
            base_q_idx: 0,
            delta_q_u_ac: 0,
            delta_q_v_ac: 0,
            implicit_output_frame: false,
            immediate_output_frame: true,
            frame_type: FrameType::Key,
            long_term_id: None,
            lr_frame_filter_class_counts: [0; 3],
            ccso_planes: [false; 3],
            ccso_luma_size_log2: None,
            mlayer_id: 0,
            tlayer_id: 0,
            num_total_refs: 0,
        }
    }
    /// The facts that AV2 § 7.23 saves for the frame `core`, or `None` when the header lacks one.
    ///
    /// `references` supplies the quantizer that a TIP output frame infers.
    pub fn from_header(
        core: &FrameHeaderCore,
        seq: &SequenceHeader,
        mlayer: EmbeddedLayerId,
        tlayer: TemporalLayerId,
        references: Option<&ReferenceHeaderState>,
    ) -> Option<Self> {
        let size = core.frame_size?;
        let (base_q_idx, delta_q_u_ac, delta_q_v_ac) =
            ReferenceHeaderState::effective_quantizer(references, core)?;
        let (ccso, inter) = (core.ccso_params.as_ref(), core.inter.as_ref());
        Some(Self {
            order_hint: core.order_hint?,
            order_hint_lsb: core.order_hint_lsb?,
            width: size.width,
            height: size.height,
            base_q_idx,
            delta_q_u_ac,
            delta_q_v_ac,
            implicit_output_frame: core.implicit_output_frame?,
            immediate_output_frame: core.immediate_output_frame?,
            frame_type: core.frame_type?,
            long_term_id: core.long_term_id.and_then(|id| u32::try_from(id).ok()),
            lr_frame_filter_class_counts: Self::lr_class_counts(core.lr_params.as_ref())?,
            ccso_planes: std::array::from_fn(|plane| {
                ccso.and_then(|c| c.planes.get(plane))
                    .is_some_and(|p| p.ccso_planes)
            }),
            ccso_luma_size_log2: core.ccso_luma_size_log2(seq),
            mlayer_id: mlayer.get(),
            tlayer_id: tlayer.get(),
            num_total_refs: inter.and_then(|i| i.num_total_refs).unwrap_or(0),
        })
    }
    /// Whether `RefFrameType[i] == INTER_FRAME`.
    pub const fn is_inter(&self) -> bool {
        matches!(self.frame_type, FrameType::Inter)
    }
    /// Whether `RefFrameType[i]` is `KEY_FRAME` or `INTRA_ONLY_FRAME`.
    pub const fn is_intra_frame(&self) -> bool {
        matches!(self.frame_type, FrameType::Key | FrameType::IntraOnly)
    }
    /// Extracts per-plane Wiener-NS frame filter class counts from parsed `lr_params`.
    ///
    /// Returns `None` when luma copies its filters from a reference with an unknown class count.
    fn lr_class_counts(lr_params: Option<&LrParams>) -> Option<[u8; 3]> {
        let mut counts = [0; 3];
        let planes = lr_params.into_iter().flat_map(|lr| &lr.planes);
        for (plane, (c, p)) in counts.iter_mut().zip(planes).enumerate() {
            if p.frame_filters_on {
                *c = if plane == 0 { p.num_filter_classes? } else { 1 };
            }
        }
        Some(counts)
    }
    /// The plane whose saved Wiener filters `plane` copies: its own, or the other chroma plane (AV2 § 5.18.7.11).
    ///
    /// Returns `None` when `RefFrameFiltersOn` is 0 for them.
    pub fn lr_filter_plane(&self, plane: usize) -> Option<usize> {
        let other = *[0, 2, 1].get(plane)?;
        let counts = &self.lr_frame_filter_class_counts;
        [plane, other].into_iter().find(|&p| counts[p] > 0)
    }
    /// The AV2 § 6.17.7.8 requirement that `core` breaks when `plane` reuses the CCSO parameters
    /// of this reference, or with `sb_reuse_ccso` its block flags.
    pub fn ccso_reuse_defect(
        &self,
        core: &FrameHeaderCore,
        seq: &SequenceHeader,
        plane: usize,
        sb_reuse_ccso: bool,
    ) -> Option<&'static str> {
        let size_8x8 = |width: u32, height: u32| (width.div_ceil(8), height.div_ceil(8));
        let size = core.frame_size.map(|s| size_8x8(s.width, s.height));
        let luma_size_log2 = core.ccso_luma_size_log2(seq);
        if self.ccso_planes.get(plane) != Some(&true) {
            Some("SavedCcsoPlanes is 0")
        } else if self.order_hint == RESTRICTED_ORDER_HINT {
            Some("RefOrderHint is RESTRICTED_OH")
        } else if !sb_reuse_ccso {
            None
        } else if size != Some(size_8x8(self.width, self.height)) {
            Some("RefMiRows or RefMiCols differs")
        } else if luma_size_log2 != self.ccso_luma_size_log2 {
            Some("SavedCcsoLumaSizeLog2 differs")
        } else {
            (luma_size_log2 != Some(CCSO_LUMA_SIZE_LOG2))
                .then_some("CcsoLumaSizeLog2 is not CCSO_LUMA_SIZE_LOG2")
        }
    }
}
impl RefSlotState {
    /// Returns whether this slot is proven valid.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid(_))
    }
    /// Borrows stored facts when this slot is valid.
    #[inline]
    pub const fn facts(&self) -> Option<&RefSlotFacts> {
        match self {
            Self::Valid(f) => Some(f),
            Self::Unknown | Self::Invalid => None,
        }
    }
    /// Mutably borrows stored facts when this slot is valid.
    #[inline]
    pub fn facts_mut(&mut self) -> Option<&mut RefSlotFacts> {
        match self {
            Self::Valid(f) => Some(f),
            Self::Unknown | Self::Invalid => None,
        }
    }
}
/// Whether `frame_type` uses the § 7.23 key/switch `first`-slot `RefValid` rule.
pub const fn is_key_or_switch(frame_type: FrameType) -> bool {
    matches!(frame_type, FrameType::Key | FrameType::Switch)
}
impl Default for ReferenceHeaderState {
    fn default() -> Self {
        Self::unknown()
    }
}
impl ReferenceHeaderState {
    /// All-unknown reference state (mid-stream join or unmodeled layer).
    pub const fn unknown() -> Self {
        Self {
            slots: [RefSlotState::Unknown; MAX_REF_FRAMES],
            counters: [0; MAX_REF_FRAMES],
            next_counter: 0,
            num_ref_frames: MAX_REF_FRAMES as u8,
            open_loop_refresh: None,
            allowed_frames: None,
            lr_frame_filter_taps: None,
            saved_gm: None,
        }
    }
    /// Empty reference state with `num_ref_frames` active slots initialized to `Invalid`.
    pub fn empty(num_ref_frames: usize) -> Self {
        let mut state = Self::unknown();
        state.clk_reset(num_ref_frames);
        state
    }
    /// Active slot count bounded to `MAX_REF_FRAMES`.
    #[inline]
    pub const fn active_len(&self) -> usize {
        let n = self.num_ref_frames as usize;
        if n > MAX_REF_FRAMES {
            MAX_REF_FRAMES
        } else {
            n
        }
    }
    /// Returns whether any slot in `0..bound` is `Unknown`.
    #[inline]
    pub fn has_unknown_slots_below(&self, bound: usize) -> bool {
        self.slots[..bound.min(MAX_REF_FRAMES)]
            .iter()
            .any(|s| matches!(s, RefSlotState::Unknown))
    }
    /// Returns whether any active slot below `num_ref_frames` is `Unknown`.
    #[inline]
    pub fn has_unknown_active_slots(&self) -> bool {
        self.has_unknown_slots_below(self.active_len())
    }
    /// Returns the state of slot `idx`, or `Unknown` when out of bounds.
    #[inline]
    pub fn slot(&self, idx: usize) -> RefSlotState {
        self.slots
            .get(idx)
            .copied()
            .unwrap_or(RefSlotState::Unknown)
    }
    /// Returns whether active slot `idx` is proven valid.
    #[inline]
    pub fn is_valid(&self, idx: usize) -> bool {
        idx < self.active_len() && self.slots[idx].is_valid()
    }
    /// Borrows facts for active slot `idx` if proven valid.
    #[inline]
    pub fn valid_facts(&self, idx: usize) -> Option<&RefSlotFacts> {
        (idx < self.active_len())
            .then(|| self.slots[idx].facts())
            .flatten()
    }
    /// Borrows facts for a valid slot, zero defaults for an active invalid slot, else `None`.
    #[inline]
    pub fn slot_facts_or_default(&self, idx: usize) -> Option<&RefSlotFacts> {
        const INVALID: RefSlotFacts = RefSlotFacts {
            immediate_output_frame: false,
            ..RefSlotFacts::minimal(0, 0, 0)
        };
        match self.slots.get(idx).filter(|_| idx < self.active_len())? {
            RefSlotState::Valid(f) => Some(f),
            RefSlotState::Invalid => Some(&INVALID),
            RefSlotState::Unknown => None,
        }
    }
    /// Returns whether `idx` is the lowest valid slot sharing `counters[idx]`.
    pub fn is_first_counter_slot(&self, idx: usize) -> bool {
        self.counters
            .get(idx)
            .is_some_and(|&c| !(0..idx).any(|p| self.slots[p].is_valid() && self.counters[p] == c))
    }
    /// Borrows retained Wiener-NS filter taps for `slot`, if present.
    pub fn lr_filter_taps(&self, slot: usize) -> Option<&SlotFrameFilterTaps> {
        self.lr_frame_filter_taps
            .as_deref()
            .and_then(|t| t.get(slot))
    }
    /// Borrows saved global-motion `(order_hints, gm_params)` for `slot`, defaulting to identity.
    #[inline]
    pub fn saved_gm_for(
        &self,
        slot: usize,
    ) -> &(SavedGlobalMotionOrderHints, SavedGlobalMotionParams) {
        self.saved_gm
            .as_deref()
            .and_then(|t| t.get(slot))
            .unwrap_or(&IDENTITY_GLOBAL_MOTION)
    }
    /// Updates saved global-motion state for refreshed slots matching `apply_refresh`.
    pub fn set_saved_gm(
        &mut self,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        saved: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    ) {
        if self.saved_gm.is_none() && saved == IDENTITY_GLOBAL_MOTION {
            return;
        }
        let bound = self.active_len();
        let refresh = |table: &mut [_; MAX_REF_FRAMES]| {
            for (i, entry) in table[..bound].iter_mut().enumerate() {
                if (refresh_frame_flags >> i) & 1 != 0 {
                    *entry = saved;
                    if is_key_or_switch {
                        break;
                    }
                }
            }
        };
        if let Some(table) = self.saved_gm.as_mut().and_then(Arc::get_mut) {
            refresh(table);
        } else {
            let mut table = self
                .saved_gm
                .as_deref()
                .copied()
                .unwrap_or([IDENTITY_GLOBAL_MOTION; MAX_REF_FRAMES]);
            refresh(&mut table);
            self.saved_gm = Some(Arc::new(table));
        }
    }
    fn clear_aux(&mut self) {
        (
            self.open_loop_refresh,
            self.allowed_frames,
            self.lr_frame_filter_taps,
            self.saved_gm,
        ) = (None, None, None, None);
    }
    /// Applies § 5.18.2 CLK reset: invalidates `0..num_ref_frames` and resets counters.
    pub fn clk_reset(&mut self, num_ref_frames: usize) {
        let bound = num_ref_frames.min(MAX_REF_FRAMES);
        self.slots[..bound].fill(RefSlotState::Invalid);
        self.slots[bound..].fill(RefSlotState::Unknown);
        (self.next_counter, self.num_ref_frames) = (0, bound as u8);
        self.clear_aux();
    }
    /// Marks all active slots `Invalid` without resetting `num_ref_frames` or `next_counter`.
    pub fn invalidate_all(&mut self) {
        let bound = self.active_len();
        self.slots[..bound].fill(RefSlotState::Invalid);
        self.slots[bound..].fill(RefSlotState::Unknown);
        (self.open_loop_refresh, self.allowed_frames) = (None, None);
    }
    /// Poisons every slot to `Unknown`.
    pub fn poison_all(&mut self) {
        self.slots = [RefSlotState::Unknown; MAX_REF_FRAMES];
        self.clear_aux();
    }
    /// Advances `next_counter`, returning the value assigned before incrementing.
    pub fn advance_counter(&mut self) -> u32 {
        let cur = self.next_counter;
        self.next_counter = self.next_counter.wrapping_add(1);
        cur
    }
    /// Applies § 7.23 slot refresh for `refresh_frame_flags` using the key/switch `first` rule.
    pub fn apply_refresh(
        &mut self,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: RefSlotFacts,
    ) {
        let bound = self.active_len();
        let counter = self.advance_counter();
        let mut first = true;
        for (i, slot) in self.slots[..bound].iter_mut().enumerate() {
            if (refresh_frame_flags >> i) & 1 != 1 {
                continue;
            }
            *slot = if !is_key_or_switch || first {
                RefSlotState::Valid(facts)
            } else {
                RefSlotState::Invalid
            };
            self.counters[i] = counter;
            first = false;
        }
    }
    /// Updates open-loop key state and `allowed_frames` before parsing a frame (§ 5.18.1 / § 5.18.2).
    pub fn prepare_for_frame(&mut self, obu_type: ObuType, first_picture_in_tu: bool) {
        if obu_type == ObuType::ClosedLoopKey {
            self.open_loop_refresh = None;
        } else if first_picture_in_tu && obu_type.is_regular_frame() {
            self.finish_open_loop();
        }
        self.allowed_frames = (!first_picture_in_tu
            && obu_type.is_regular_frame()
            && obu_type != ObuType::OpenLoopKey)
            .then(|| self.open_loop_refresh_mask())
            .flatten();
    }
    /// Records a parsed frame's refresh flags into open-loop key tracking (§ 5.18.2).
    pub fn note_open_loop_frame(
        &mut self,
        mlayer: EmbeddedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        refresh_frame_flags: u32,
    ) {
        if obu_type == ObuType::ClosedLoopKey {
            self.open_loop_refresh = None;
        } else if obu_type == ObuType::OpenLoopKey {
            self.open_loop_refresh.get_or_insert([0; MAX_NUM_MLAYERS])[usize::from(mlayer.get())] =
                refresh_frame_flags;
        } else if !first_picture_in_tu
            && obu_type.is_regular_frame()
            && let Some(refreshed) = self.open_loop_refresh.as_mut()
        {
            refreshed[usize::from(mlayer.get())] |= refresh_frame_flags;
        }
    }
    /// Restricts `RefOrderHint` for switch-frame layers, returning a bitmask of restricted slots.
    pub fn restrict_for_switch(
        &mut self,
        current_layer: EmbeddedLayerId,
        presence: MLayerPresenceMap,
    ) -> u32 {
        let mut mask = 0u32;
        let bound = self.active_len();
        for (i, slot) in self.slots[..bound].iter_mut().enumerate() {
            if let RefSlotState::Valid(f) = slot
                && presence.is_present(EmbeddedLayerId::from_bits(f.mlayer_id), current_layer)
            {
                f.order_hint = RESTRICTED_ORDER_HINT;
                mask |= 1u32 << i;
            }
        }
        mask
    }
    /// Returns `self`, or a switch-restricted copy for a restricted `SWITCH` frame (§ 5.18.2).
    pub fn with_switch_restriction<'a>(
        &'a self,
        core: &FrameHeaderCore,
        mlayer: EmbeddedLayerId,
        presence: MLayerPresenceMap,
    ) -> std::borrow::Cow<'a, Self> {
        if core.frame_type == Some(FrameType::Switch)
            && core.restricted_prediction_switch == Some(true)
        {
            let mut copy = self.clone();
            copy.restrict_for_switch(mlayer, presence);
            std::borrow::Cow::Owned(copy)
        } else {
            std::borrow::Cow::Borrowed(self)
        }
    }
    /// Selects the § 7.9 TIP past/future reference pair for `order_hint` and `ref_frame_idx`.
    pub fn tip_reference_pair(
        &self,
        order_hint: u32,
        ref_frame_idx: &[u32],
    ) -> Option<[(u32, &RefSlotFacts); 2]> {
        let current = i32::try_from(order_hint).ok()?;
        let mut refs = crate::tile::InlineVec::<ReferenceOrderEntry, REFS_PER_FRAME>::default();
        for &slot in ref_frame_idx {
            let idx = slot as usize;
            let hint = self.valid_facts(idx)?.order_hint;
            if hint != RESTRICTED_ORDER_HINT {
                refs.push(ReferenceOrderEntry::new(idx, hint)?)?;
            }
        }
        let [past, future] = ReferenceOrder::new(&mut refs, current).tip_pair()?;
        Some([
            (past.index as u32, self.valid_facts(past.index)?),
            (future.index as u32, self.valid_facts(future.index)?),
        ])
    }
    /// Returns `(base_q_idx, delta_q_u_ac, delta_q_v_ac)` from `core` or inferred TIP quantizer.
    fn effective_quantizer(
        state: Option<&Self>,
        core: &FrameHeaderCore,
    ) -> Option<(u32, i32, i32)> {
        if let Some(q) = core.quantization_params {
            return Some((q.base_q_idx, q.delta_q_u_ac, q.delta_q_v_ac));
        }
        let inter = core
            .inter
            .as_ref()
            .filter(|i| i.tip_frame_mode == Some(TipFrameMode::AsOutput))?;
        let [(_, past), (_, future)] =
            state?.tip_reference_pair(core.order_hint?, &inter.ref_frame_idx)?;
        let avg = |a: i32, b: i32| ((i64::from(a) + i64::from(b) + 1) >> 1) as i32;
        Some((
            ((u64::from(past.base_q_idx) + u64::from(future.base_q_idx) + 1) >> 1) as u32,
            avg(past.delta_q_u_ac, future.delta_q_u_ac),
            avg(past.delta_q_v_ac, future.delta_q_v_ac),
        ))
    }
    fn open_loop_refresh_mask(&self) -> Option<u32> {
        self.open_loop_refresh
            .as_ref()
            .map(|m| m.iter().fold(0, |acc, &x| acc | x))
    }
    fn finish_open_loop(&mut self) {
        let Some(refreshed) = self.open_loop_refresh_mask() else {
            return;
        };
        self.open_loop_refresh = None;
        let bound = self.active_len();
        for (i, slot) in self.slots[..bound].iter_mut().enumerate() {
            if (refreshed >> i) & 1 == 0
                && matches!(slot, RefSlotState::Valid(f) if f.long_term_id.is_none())
            {
                *slot = RefSlotState::Invalid;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_bounds_clk_shrink_and_long_term_id_invariants() {
        let mut s = ReferenceHeaderState::empty(6);
        let mut f = RefSlotFacts::minimal(64, 64, 3);
        f.long_term_id = Some(5);
        s.apply_refresh(0b0100_0101, true, f);
        assert!(
            s.valid_facts(0).is_some_and(|f| f.long_term_id == Some(5))
                && s.slot(2) == RefSlotState::Invalid
                && s.slot(6) == RefSlotState::Unknown
                && s.valid_facts(6).is_none()
        );
        let mut f2 = RefSlotFacts::minimal(128, 128, 4);
        f2.frame_type = FrameType::Inter;
        s.apply_refresh(0b0010_0000, false, f2);
        assert!(s.valid_facts(5).is_some() && s.counters[5] == 1);
        s.clk_reset(4);
        assert!(
            s.valid_facts(5).is_none()
                && s.slot(5) == RefSlotState::Unknown
                && s.has_unknown_slots_below(6)
                && !s.has_unknown_active_slots()
        );
        let mut st = ReferenceHeaderState::empty(3);
        let (mut hints, params) = IDENTITY_GLOBAL_MOTION;
        st.set_saved_gm(7, false, (hints, params));
        assert!(st.saved_gm.is_none());
        hints[0] = 4;
        st.set_saved_gm(0b1111, false, (hints, params));
        let prev = st.clone();
        hints[0] = 9;
        st.set_saved_gm(0b110, true, (hints, params));
        assert_eq!(
            (
                prev.saved_gm_for(1).0[0],
                st.saved_gm_for(1).0[0],
                st.saved_gm_for(2).0[0],
                st.saved_gm_for(3).0[0]
            ),
            (4, 9, 4, 0)
        );
        let ptr = st.saved_gm.as_ref().map(Arc::as_ptr);
        st.set_saved_gm(0b100, false, (hints, params));
        assert_eq!(
            (
                st.saved_gm.as_ref().map(Arc::as_ptr),
                st.saved_gm_for(2).0[0],
                prev.saved_gm_for(2).0[0]
            ),
            (ptr, 9, 4)
        );
        let (l0, l1) = (EmbeddedLayerId::from_bits(0), EmbeddedLayerId::from_bits(1));
        let pres = crate::headers::sequence::MLayerDependencyMap::default_for(l1).presence_map();
        assert!(pres.is_present(l1, l0) && !pres.is_present(l0, l1));
        let mut base = ReferenceHeaderState::empty(4);
        let (mut f0, mut f1) = (
            RefSlotFacts::minimal(64, 64, 10),
            RefSlotFacts::minimal(64, 64, 11),
        );
        (f0.mlayer_id, f1.mlayer_id) = (0, 1);
        (base.slots[0], base.slots[1]) = (RefSlotState::Valid(f0), RefSlotState::Valid(f1));
        let mut on_l0 = base.clone();
        assert_eq!(
            (
                on_l0.restrict_for_switch(l0, pres),
                on_l0.valid_facts(0).unwrap().order_hint,
                on_l0.valid_facts(1).unwrap().order_hint
            ),
            (0b11, RESTRICTED_ORDER_HINT, RESTRICTED_ORDER_HINT)
        );
        assert_eq!(
            (
                base.restrict_for_switch(l1, pres),
                base.valid_facts(0).unwrap().order_hint,
                base.valid_facts(1).unwrap().order_hint
            ),
            (0b10, 10, RESTRICTED_ORDER_HINT)
        );
    }
}
