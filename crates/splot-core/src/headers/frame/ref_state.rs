// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical per-extended-layer AV2 § 7.23 reference-frame header state.

use std::sync::Arc;

use crate::headers::sequence::{MAX_NUM_MLAYERS, MAX_REF_FRAMES, MLayerPresenceMap};
use crate::types::{EmbeddedLayerId, ObuType};

use super::get_ref_frames::{RESTRICTED_ORDER_HINT, ReferenceOrder, ReferenceOrderEntry};
use super::global_motion::{
    GlobalMotionRef, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
use super::info::{FrameHeaderCore, FrameType};
use super::inter::TipFrameMode;
use super::restoration::{LrParams, SlotFrameFilterTaps};

/// Identity global-motion state for a frame with no references (§ 7.23).
pub const IDENTITY_GLOBAL_MOTION: (u32, SavedGlobalMotionOrderHints, SavedGlobalMotionParams) = (
    0,
    [0; REFS_PER_FRAME],
    [GlobalMotionRef::identity().gm_params; REFS_PER_FRAME],
);

/// Modeled § 7.23 header facts stored in one valid reference slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefSlotFacts {
    /// `RefOrderHint[i]` (§ 7.23).
    pub order_hint: u32,
    /// `RefOrderHintLsbs[i]` (§ 7.23).
    pub order_hint_lsb: u32,
    /// `RefFrameWidth[i]` (§ 7.23).
    pub width: u32,
    /// `RefFrameHeight[i]` (§ 7.23).
    pub height: u32,
    /// `RefBaseQIdx[i]` (§ 7.23).
    pub base_q_idx: u32,
    /// `RefDeltaQUAc[i]` (§ 7.23).
    pub delta_q_u_ac: i32,
    /// `RefDeltaQVAc[i]` (§ 7.23).
    pub delta_q_v_ac: i32,
    /// `RefImplicitOutputFrame[i]` (§ 7.23).
    pub implicit_output_frame: bool,
    /// `RefImmediateOutputFrame[i]` (§ 7.23).
    pub immediate_output_frame: bool,
    /// `RefFrameType[i]` (§ 7.23).
    pub frame_type: FrameType,
    /// `RefLongTermId[i]` (§ 7.23); `None` models the `-1` sentinel.
    pub long_term_id: Option<u32>,
    /// Retained frame-level Wiener-NS filter class counts per plane.
    pub lr_frame_filter_class_counts: [u8; 3],
    /// `RefMLayerId[i]` (§ 7.23).
    pub mlayer_id: u8,
    /// `RefTLayerId[i]` (§ 7.23).
    pub tlayer_id: u8,
    /// `RefNumTotalRefs[i]` (§ 7.23).
    pub num_total_refs: u32,
}

impl RefSlotFacts {
    /// Constructs minimal valid slot facts for a frame of `width x height` at `order_hint`.
    #[must_use]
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
            mlayer_id: 0,
            tlayer_id: 0,
            num_total_refs: IDENTITY_GLOBAL_MOTION.0,
        }
    }

    /// AV2 § 7.9 `is_ref_motion_field_eligible_by_frame_type`.
    #[must_use]
    pub const fn is_motion_field_eligible_by_frame_type(&self) -> bool {
        !self.is_intra_frame()
    }

    /// Whether `RefFrameType[i] == INTER_FRAME`.
    #[must_use]
    pub const fn is_inter(&self) -> bool {
        matches!(self.frame_type, FrameType::Inter)
    }

    /// Whether `RefFrameType[i]` is `KEY_FRAME` or `INTRA_ONLY_FRAME`.
    #[must_use]
    pub const fn is_intra_frame(&self) -> bool {
        matches!(self.frame_type, FrameType::Key | FrameType::IntraOnly)
    }

    /// `[RefDeltaQUAc[i], RefDeltaQVAc[i]]`.
    #[must_use]
    pub const fn chroma_ac_deltas(&self) -> [i32; 2] {
        [self.delta_q_u_ac, self.delta_q_v_ac]
    }
    /// Extracts per-plane Wiener-NS frame filter class counts from parsed loop-restoration parameters.
    #[must_use]
    pub fn lr_class_counts(lr_params: Option<&LrParams>) -> [u8; 3] {
        let mut counts = [0; 3];
        if let Some(lr) = lr_params {
            for (p, params) in lr.planes.iter().enumerate() {
                if params.frame_filters_on {
                    counts[p] = params.num_filter_classes.unwrap_or(1);
                }
            }
        }
        counts
    }
}

/// One reference-frame slot's modeled § 7.23 validity and facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefSlotState {
    /// Slot state is unestablished or poisoned (mid-stream join or unparsable prior refresh).
    Unknown,
    /// `RefValid[i] == 0` is proven (cleared by CLK/OLK/key/switch invalidation).
    Invalid,
    /// `RefValid[i] == 1` is proven with retained § 7.23 facts.
    Valid(RefSlotFacts),
}

impl RefSlotState {
    /// Returns whether this slot is proven valid.
    #[inline]
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid(_))
    }

    /// Borrows stored facts when this slot is valid.
    #[inline]
    #[must_use]
    pub const fn facts(&self) -> Option<&RefSlotFacts> {
        match self {
            Self::Valid(facts) => Some(facts),
            Self::Unknown | Self::Invalid => None,
        }
    }

    /// Mutably borrows stored facts when this slot is valid.
    #[inline]
    pub fn facts_mut(&mut self) -> Option<&mut RefSlotFacts> {
        match self {
            Self::Valid(facts) => Some(facts),
            Self::Unknown | Self::Invalid => None,
        }
    }
}

/// Whether `frame_type` uses the § 7.23 key/switch `first`-slot `RefValid` rule.
#[must_use]
pub const fn is_key_or_switch(frame_type: FrameType) -> bool {
    matches!(frame_type, FrameType::Key | FrameType::Switch)
}

/// Canonical per-extended-layer § 7.23 reference-frame header state shared by `splot-core`, `splot-validate`, `splot-decode`, and `splot-encode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHeaderState {
    /// Per-slot § 7.23 validity and header facts (`0..MAX_REF_FRAMES`).
    pub slots: [RefSlotState; MAX_REF_FRAMES],
    /// `RefCounter[i]` (§ 7.23), identifying slots holding the same frame.
    pub counters: [u32; MAX_REF_FRAMES],
    /// Counter assigned to the next refreshed frame.
    pub next_counter: u32,
    /// Active sequence `NumRefFrames` bound (`<= MAX_REF_FRAMES`).
    pub num_ref_frames: u8,
    /// § 5.18.2 `OlkRefresh` per embedded layer while an open-loop key TU is open.
    pub open_loop_refresh: Option<[u32; MAX_NUM_MLAYERS]>,
    /// § 5.18.1 `AllowedFrames` mask for the frame being prepared (`None` means `-1`).
    pub allowed_frames: Option<u32>,
    /// Optional per-slot retained Wiener-NS filter taps (`None` when taps are not retained).
    pub lr_frame_filter_taps: Option<Arc<[SlotFrameFilterTaps]>>,
    /// Cold per-slot § 7.23 `SavedOrderHints` / `SavedGmParams` (`None` when all slots are identity).
    pub saved_gm:
        Option<Arc<[(SavedGlobalMotionOrderHints, SavedGlobalMotionParams); MAX_REF_FRAMES]>>,
}

impl Default for ReferenceHeaderState {
    fn default() -> Self {
        Self::unknown()
    }
}

impl ReferenceHeaderState {
    /// All-unknown reference state (mid-stream join or unmodeled layer).
    #[must_use]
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
    #[must_use]
    pub fn empty(num_ref_frames: usize) -> Self {
        let mut state = Self::unknown();
        state.clk_reset(num_ref_frames);
        state
    }

    /// Active slot count bounded to `MAX_REF_FRAMES`.
    #[inline]
    #[must_use]
    pub const fn active_len(&self) -> usize {
        let n = self.num_ref_frames as usize;
        if n > MAX_REF_FRAMES {
            MAX_REF_FRAMES
        } else {
            n
        }
    }

    /// Returns whether any slot in `0..bound` (clamped to `MAX_REF_FRAMES`) is `Unknown`.
    #[inline]
    #[must_use]
    pub fn has_unknown_slots_below(&self, bound: usize) -> bool {
        self.slots[..bound.min(MAX_REF_FRAMES)]
            .iter()
            .any(|s| matches!(s, RefSlotState::Unknown))
    }

    /// Returns whether any active slot below `num_ref_frames` is `Unknown`.
    #[inline]
    #[must_use]
    pub fn has_unknown_active_slots(&self) -> bool {
        self.has_unknown_slots_below(self.active_len())
    }

    /// Returns the state of slot `idx`, or `Unknown` when out of bounds.
    #[inline]
    #[must_use]
    pub fn slot(&self, idx: usize) -> RefSlotState {
        self.slots
            .get(idx)
            .copied()
            .unwrap_or(RefSlotState::Unknown)
    }

    /// Returns whether active slot `idx` is proven valid.
    #[inline]
    #[must_use]
    pub fn is_valid(&self, idx: usize) -> bool {
        idx < self.active_len() && self.slots[idx].is_valid()
    }

    /// Borrows facts for active slot `idx` if proven valid.
    #[inline]
    #[must_use]
    pub fn valid_facts(&self, idx: usize) -> Option<&RefSlotFacts> {
        (idx < self.active_len())
            .then(|| self.slots[idx].facts())
            .flatten()
    }

    /// Borrows stored facts for a valid slot, zero/identity defaults for an active invalid slot, or `None` when `idx` is outside `active_len()` or `Unknown`.
    #[inline]
    #[must_use]
    pub fn slot_facts_or_default(&self, idx: usize) -> Option<&RefSlotFacts> {
        const INVALID_SLOT_FACTS: RefSlotFacts = RefSlotFacts {
            immediate_output_frame: false,
            ..RefSlotFacts::minimal(0, 0, 0)
        };
        if idx >= self.active_len() {
            return None;
        }
        match &self.slots[idx] {
            RefSlotState::Valid(facts) => Some(facts),
            RefSlotState::Invalid => Some(&INVALID_SLOT_FACTS),
            RefSlotState::Unknown => None,
        }
    }

    /// Returns `Some(facts.long_term_id)` if slot `idx` is proven valid, else `None`.
    #[must_use]
    pub fn slot_long_term_id(&self, idx: usize) -> Option<Option<u32>> {
        self.valid_facts(idx).map(|f| f.long_term_id)
    }

    /// Returns whether `idx` is the lowest valid slot sharing `counters[idx]`.
    #[must_use]
    pub fn is_first_counter_slot(&self, idx: usize) -> bool {
        let Some(&counter) = self.counters.get(idx) else {
            return false;
        };
        for prior in 0..idx {
            if self.slots[prior].is_valid() && self.counters[prior] == counter {
                return false;
            }
        }
        true
    }

    /// Borrows retained Wiener-NS filter taps for `slot`, if present.
    #[must_use]
    pub fn lr_filter_taps(&self, slot: usize) -> Option<&SlotFrameFilterTaps> {
        self.lr_frame_filter_taps
            .as_deref()
            .and_then(|taps| taps.get(slot))
    }

    /// Borrows saved global-motion `(order_hints, gm_params)` for `slot`, defaulting to identity.
    #[inline]
    #[must_use]
    pub fn saved_gm_for(
        &self,
        slot: usize,
    ) -> &(SavedGlobalMotionOrderHints, SavedGlobalMotionParams) {
        const IDENTITY: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams) =
            (IDENTITY_GLOBAL_MOTION.1, IDENTITY_GLOBAL_MOTION.2);
        self.saved_gm
            .as_deref()
            .and_then(|table| table.get(slot))
            .unwrap_or(&IDENTITY)
    }

    /// Updates saved global-motion state for refreshed slots matching `apply_refresh`.
    pub fn set_saved_gm(
        &mut self,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        order_hints: SavedGlobalMotionOrderHints,
        gm_params: SavedGlobalMotionParams,
    ) {
        let is_identity =
            order_hints == IDENTITY_GLOBAL_MOTION.1 && gm_params == IDENTITY_GLOBAL_MOTION.2;
        if self.saved_gm.is_none() && is_identity {
            return;
        }
        let bound = self.active_len();
        let refresh = |table: &mut [_; MAX_REF_FRAMES]| {
            for (i, entry) in table[..bound].iter_mut().enumerate() {
                if (refresh_frame_flags >> i) & 1 != 0 {
                    *entry = (order_hints, gm_params);
                    if is_key_or_switch {
                        break;
                    }
                }
            }
        };
        if let Some(table) = self.saved_gm.as_mut().and_then(Arc::get_mut) {
            refresh(table);
        } else {
            let mut table =
                self.saved_gm.as_deref().copied().unwrap_or(
                    [(IDENTITY_GLOBAL_MOTION.1, IDENTITY_GLOBAL_MOTION.2); MAX_REF_FRAMES],
                );
            refresh(&mut table);
            self.saved_gm = Some(Arc::new(table));
        }
    }

    /// Applies § 5.18.2 CLK reset: invalidates `0..num_ref_frames`, clears upper slots, and resets counters.
    pub fn clk_reset(&mut self, num_ref_frames: usize) {
        let bound = num_ref_frames.min(MAX_REF_FRAMES);
        self.slots[..bound].fill(RefSlotState::Invalid);
        self.slots[bound..].fill(RefSlotState::Unknown);
        self.next_counter = 0;
        self.num_ref_frames = bound as u8;
        self.open_loop_refresh = None;
        self.allowed_frames = None;
        self.lr_frame_filter_taps = None;
        self.saved_gm = None;
    }

    /// Marks all active slots `Invalid` without resetting `num_ref_frames` or `next_counter`.
    pub fn invalidate_all(&mut self) {
        let bound = self.active_len();
        self.slots[..bound].fill(RefSlotState::Invalid);
        self.slots[bound..].fill(RefSlotState::Unknown);
        self.open_loop_refresh = None;
        self.allowed_frames = None;
    }

    /// Poisons every slot to `Unknown` when a frame's refresh mask could not be grounded.
    pub fn poison_all(&mut self) {
        self.slots = [RefSlotState::Unknown; MAX_REF_FRAMES];
        self.open_loop_refresh = None;
        self.allowed_frames = None;
        self.lr_frame_filter_taps = None;
        self.saved_gm = None;
    }

    /// Advances `next_counter`, returning the counter value assigned before incrementing.
    pub fn advance_counter(&mut self) -> u32 {
        let current = self.next_counter;
        self.next_counter = self.next_counter.wrapping_add(1);
        current
    }

    /// Applies § 7.23 slot refresh for `refresh_frame_flags` using the key/switch `first` rule.
    pub fn apply_refresh(
        &mut self,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: RefSlotFacts,
    ) -> u32 {
        let bound = self.active_len();
        let counter = self.advance_counter();
        let mut first = true;
        for (i, slot) in self.slots[..bound].iter_mut().enumerate() {
            if (refresh_frame_flags >> i) & 1 != 1 {
                continue;
            }
            let valid = !is_key_or_switch || first;
            *slot = if valid {
                RefSlotState::Valid(facts)
            } else {
                RefSlotState::Invalid
            };
            self.counters[i] = counter;
            first = false;
        }
        counter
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

    /// Restricts `RefOrderHint` for switch-frame layers per `MLayerPresenceMap[RefMLayerId[i]][obu_mlayer_id]`, returning a bitmask of restricted slots.
    pub fn restrict_for_switch(
        &mut self,
        current_layer: EmbeddedLayerId,
        presence: MLayerPresenceMap,
    ) -> u32 {
        let mut mask = 0u32;
        let bound = self.active_len();
        for (i, slot) in self.slots[..bound].iter_mut().enumerate() {
            if let RefSlotState::Valid(facts) = slot
                && presence.is_present(EmbeddedLayerId::from_bits(facts.mlayer_id), current_layer)
            {
                facts.order_hint = RESTRICTED_ORDER_HINT;
                mask |= 1u32 << i;
            }
        }
        mask
    }

    /// Returns `self`, or a switch-restricted copy when `core` is a restricted `SWITCH` frame (§ 5.18.2).
    #[must_use]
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
    #[must_use]
    pub fn tip_reference_pair(
        &self,
        order_hint: u32,
        ref_frame_idx: &[u32],
    ) -> Option<[(u32, &RefSlotFacts); 2]> {
        let current = i32::try_from(order_hint).ok()?;
        let mut refs = crate::tile::InlineVec::<ReferenceOrderEntry, REFS_PER_FRAME>::default();
        for &slot in ref_frame_idx {
            let index = slot as usize;
            let hint = self.valid_facts(index)?.order_hint;
            if hint != RESTRICTED_ORDER_HINT {
                refs.push(ReferenceOrderEntry::new(index, hint)?)?;
            }
        }
        let [past, future] = ReferenceOrder::new(&mut refs, current).tip_pair()?;
        Some([
            (past.index as u32, self.valid_facts(past.index)?),
            (future.index as u32, self.valid_facts(future.index)?),
        ])
    }

    /// Returns `(base_q_idx, delta_q_u_ac, delta_q_v_ac)` from `core`, inferring § 5.18.2 TIP output quantizer from `state` when omitted.
    #[must_use]
    pub fn effective_quantizer(
        state: Option<&Self>,
        core: &FrameHeaderCore,
    ) -> Option<(u32, i32, i32)> {
        if let Some(q) = core.quantization_params {
            return Some((q.base_q_idx, q.delta_q_u_ac, q.delta_q_v_ac));
        }
        let inter = core.inter.as_ref()?;
        if inter.tip_frame_mode != Some(TipFrameMode::AsOutput) {
            return None;
        }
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
            .map(|masks| masks.iter().fold(0, |combined, &mask| combined | mask))
    }

    fn finish_open_loop(&mut self) {
        let Some(refreshed) = self.open_loop_refresh_mask() else {
            return;
        };
        self.open_loop_refresh = None;
        let bound = self.active_len();
        for (index, slot) in self.slots[..bound].iter_mut().enumerate() {
            if (refreshed >> index) & 1 == 0
                && matches!(slot, RefSlotState::Valid(facts) if facts.long_term_id.is_none())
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
        assert_eq!(s.apply_refresh(0b0100_0101, true, f), 0);
        assert!(s.is_valid(0) && s.slot_long_term_id(0) == Some(Some(5)));
        assert_eq!(s.slot(2), RefSlotState::Invalid);
        assert_eq!(s.slot(6), RefSlotState::Unknown);
        assert!(s.valid_facts(6).is_none());
        let mut f2 = RefSlotFacts::minimal(128, 128, 4);
        f2.frame_type = FrameType::Inter;
        assert_eq!(s.apply_refresh(0b0010_0000, false, f2), 1);
        assert!(s.valid_facts(5).is_some() && s.counters[5] == 1);
        s.clk_reset(4);
        assert!(s.valid_facts(5).is_none() && s.slot(5) == RefSlotState::Unknown);
        assert!(s.has_unknown_slots_below(6) && !s.has_unknown_active_slots());
    }

    #[test]
    fn saved_motion_refresh_keeps_the_previous_snapshot() {
        let mut state = ReferenceHeaderState::empty(3);
        let (_, mut hints, params) = IDENTITY_GLOBAL_MOTION;
        state.set_saved_gm(7, false, hints, params);
        assert!(state.saved_gm.is_none());
        hints[0] = 4;
        state.set_saved_gm(0b1111, false, hints, params);
        let previous = state.clone();
        hints[0] = 9;
        state.set_saved_gm(0b110, true, hints, params);
        assert_eq!(previous.saved_gm_for(1).0[0], 4);
        assert_eq!(state.saved_gm_for(1).0[0], 9);
        assert_eq!(state.saved_gm_for(2).0[0], 4);
        assert_eq!(state.saved_gm_for(3).0[0], 0);
        let storage = state.saved_gm.as_ref().map(Arc::as_ptr);
        state.set_saved_gm(0b100, false, hints, params);
        assert_eq!(state.saved_gm.as_ref().map(Arc::as_ptr), storage);
        assert_eq!(state.saved_gm_for(2).0[0], 9);
        assert_eq!(previous.saved_gm_for(2).0[0], 4);
    }

    #[test]
    fn restrict_for_switch_follows_spec_presence_direction() {
        use crate::headers::sequence::MLayerDependencyMap;

        let l0 = EmbeddedLayerId::from_bits(0);
        let l1 = EmbeddedLayerId::from_bits(1);
        let presence = MLayerDependencyMap::default_for(l1).presence_map();
        assert!(presence.is_present(l1, l0) && !presence.is_present(l0, l1));

        let mut base = ReferenceHeaderState::empty(4);
        let mut f0 = RefSlotFacts::minimal(64, 64, 10);
        f0.mlayer_id = 0;
        let mut f1 = RefSlotFacts::minimal(64, 64, 11);
        f1.mlayer_id = 1;
        base.slots[0] = RefSlotState::Valid(f0);
        base.slots[1] = RefSlotState::Valid(f1);

        let mut on_l0 = base.clone();
        assert_eq!(on_l0.restrict_for_switch(l0, presence), 0b11);
        assert_eq!(
            on_l0.valid_facts(0).unwrap().order_hint,
            RESTRICTED_ORDER_HINT
        );
        assert_eq!(
            on_l0.valid_facts(1).unwrap().order_hint,
            RESTRICTED_ORDER_HINT
        );

        let mut on_l1 = base;
        assert_eq!(on_l1.restrict_for_switch(l1, presence), 0b10);
        assert_eq!(on_l1.valid_facts(0).unwrap().order_hint, 10);
        assert_eq!(
            on_l1.valid_facts(1).unwrap().order_hint,
            RESTRICTED_ORDER_HINT
        );
    }
}
