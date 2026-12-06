// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-extended-layer reference state (AV2 § 7.23,
//! `docs/spec/av2/1.0.0/07-decoding-process.md#s-7-23`).
//!
//! Refreshes store parsed frame facts; key/switch frames validate only the lowest
//! refreshed slot. A CLK at the start of a temporal unit first invalidates the
//! active slots (§ 5.18.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`).
//! Mid-stream joins begin with unknown slots. An incomplete or ambiguous frame
//! poisons every slot because its refresh mask is unknown. Only proven-invalid
//! references produce findings; external HLS cannot establish reference buffers.

use splot_core::headers::frame::{
    FrameReferenceStateView, FrameType, GlobalMotionRef, REFS_PER_FRAME,
    SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
};
use splot_core::headers::sequence::MAX_NUM_MLAYERS;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};

/// `NUM_REF_FRAMES` — the number of reference-frame slots (AV2 v1.0.0 § 3, symbol
/// table mirror `03-symbols.md` :607: "NUM_REF_FRAMES 16"). The § 7.23 loop runs `i`
/// over `0..NUM_REF_FRAMES`; the active sequence header's `NumRefFrames` (≤ 16) bounds
/// how many of those slots the CLK reset and `allFrames` mask touch.
pub(crate) const NUM_REF_FRAMES: usize = 16;

/// One reference-frame slot's modeled § 7.23 state.
///
/// Only the reference-state subset required for later frame-header parsing and conformance
/// checks is modeled; reconstruction-only state remains in the decoder runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::large_enum_variant)]
pub(crate) enum SlotState {
    /// The slot's state is not known to the validator: it was never established in this
    /// modeled run, or a frame whose refresh mask could not be parsed may have written
    /// it. A reference against an `Unknown` slot is undecidable and drops to silence.
    Unknown,
    /// `RefValid[ i ] == 0` is **proven**: a CLK reset cleared the slot and no later
    /// parsed frame re-validated it (§ 5.18.2 :4449-4455 / § 7.23). A reference against a
    /// proven-invalid slot is a decidable conformance defect.
    ProvenInvalid,
    /// `RefValid[ i ] == 1` is proven, with the stored § 7.23 facts.
    Valid(SlotFacts),
}

/// The § 7.23 facts needed for reference parsing and conformance checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotFacts {
    /// `RefOrderHint[ i ]` (§ 7.23).
    pub(crate) order_hint: u32,
    /// `RefOrderHintLsbs[ i ]` (§ 7.23).
    pub(crate) order_hint_lsb: u32,
    /// `RefFrameWidth[ i ]` (§ 7.23 :14102).
    pub(crate) width: u32,
    /// `RefFrameHeight[ i ]` (§ 7.23 :14103).
    pub(crate) height: u32,
    /// `RefBaseQIdx[ i ]` (§ 7.23), used by § 7.7 reference ranking.
    pub(crate) base_q_idx: u32,
    /// `RefDeltaQUAc[ i ]` (§ 7.23).
    pub(crate) delta_q_u_ac: i32,
    /// `RefDeltaQVAc[ i ]` (§ 7.23).
    pub(crate) delta_q_v_ac: i32,
    /// `RefImplicitOutputFrame[ i ]` (§ 7.23).
    pub(crate) implicit_output_frame: bool,
    /// `RefImmediateOutputFrame[ i ]` (§ 7.23).
    pub(crate) immediate_output_frame: bool,
    /// `RefFrameType[ i ]` (§ 7.23).
    pub(crate) frame_type: FrameType,
    /// `RefLongTermId[ i ]` (§ 7.23 :14113), the slot's modeled long-term id. `None` models
    /// the spec's `-1` sentinel ("not a long-term reference frame"); `Some(id)` is a KEY
    /// frame's `LongTermId = long_term_id_plus_1 - 1` (§ 5.18.2 mirror :4231-4239), the only
    /// frame type that establishes a non-`-1` `LongTermId`. The § 6.17.2 RAS
    /// `long_term_id_in_use(RefLongTermId[ ref_frame_idx[i] ])` check (mirror :4615-4616)
    /// reads this for the slots a RAS frame selects.
    pub(crate) long_term_id: Option<u32>,
    /// Per-plane retained Wiener-NS class counts used by the § 5.18 filter dictionary.
    pub(crate) lr_frame_filter_class_counts: [u8; 3],
    /// `RefMLayerId[ i ]` (§ 7.23).
    pub(crate) mlayer_id: u8,
    /// `RefTLayerId[ i ]` (§ 7.23).
    pub(crate) tlayer_id: u8,
    /// `RefNumTotalRefs[ i ]`, `SavedOrderHints[ i ]` and `SavedGmParams[ i ]` (§ 7.23),
    /// read by the § 5.18.9.1 `global_motion_params()` base-warp selection.
    pub(crate) global_motion: (u32, SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
}

impl SlotFacts {
    /// AV2 § 7.9 `is_ref_motion_field_eligible_by_frame_type`.
    pub(crate) const fn is_motion_field_eligible_by_frame_type(&self) -> bool {
        !matches!(self.frame_type, FrameType::Key | FrameType::IntraOnly)
    }
}

/// One extended layer's reference buffer, matching its CVS reset scope (§ 7.3.6).
#[derive(Debug, Clone)]
struct LayerReferenceState {
    /// The `NUM_REF_FRAMES` slots. Initialized all-[`SlotState::Unknown`] (a fresh /
    /// mid-stream-join layer has an unestablished buffer).
    slots: [SlotState; NUM_REF_FRAMES],
    /// `RefCounter[ i ]` (§ 7.23), identifying slots holding the same frame.
    counters: [u32; NUM_REF_FRAMES],
    next_counter: u32,
    /// `NumRefFrames` of the last CLK reset: the § 5.18 reference loops read only slots
    /// below it. [`NUM_REF_FRAMES`] until a CLK reset is seen.
    num_ref_frames: usize,
    /// § 5.18.2 `OlkRefresh` per embedded layer; `None` means no pending OLK.
    open_loop_refresh: Option<[u32; MAX_NUM_MLAYERS]>,
    allowed_frames: Option<u32>,
}

impl Default for LayerReferenceState {
    fn default() -> Self {
        Self {
            slots: [SlotState::Unknown; NUM_REF_FRAMES],
            counters: [0; NUM_REF_FRAMES],
            next_counter: 0,
            num_ref_frames: NUM_REF_FRAMES,
            open_loop_refresh: None,
            allowed_frames: None,
        }
    }
}

impl LayerReferenceState {
    /// Applies the § 5.18.2 CLK reset: `RefValid[ i ] = 0` for `i` in
    /// `0..numRefFrames` (mirror :4449-4455). Slots at or beyond `numRefFrames` are not
    /// touched by the reset (the loop bound is `NumRefFrames`), but a conformant stream
    /// never references them; they keep their prior state.
    fn clk_reset(&mut self, num_ref_frames: usize) {
        let bound = num_ref_frames.min(NUM_REF_FRAMES);
        for slot in &mut self.slots[..bound] {
            *slot = SlotState::ProvenInvalid;
        }
        self.next_counter = 0;
        self.num_ref_frames = bound;
        self.open_loop_refresh = None;
        self.allowed_frames = None;
    }

    /// Applies the § 7.23 update for a parsed frame: for each set bit of
    /// `refresh_frame_flags`, store the frame's facts into that slot and set its
    /// `RefValid` per the key/switch `first` rule (mirror :14095-14124).
    fn apply_refresh(
        &mut self,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: SlotFacts,
    ) {
        let counter = self.next_counter;
        self.next_counter = self.next_counter.wrapping_add(1);
        let mut first = true;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if (refresh_frame_flags >> i) & 1 != 1 {
                continue;
            }
            let ref_valid = if is_key_or_switch { first } else { true };
            *slot = if ref_valid {
                SlotState::Valid(facts)
            } else {
                SlotState::ProvenInvalid
            };
            self.counters[i] = counter;
            first = false;
        }
    }

    /// Poisons every slot to [`SlotState::Unknown`]: the resting state when a frame's
    /// refresh mask could not be parsed (it may have refreshed any slot).
    fn poison_all(&mut self) {
        self.slots = [SlotState::Unknown; NUM_REF_FRAMES];
        self.open_loop_refresh = None;
        self.allowed_frames = None;
    }

    fn prepare_for_frame(&mut self, obu_type: ObuType, first_picture_in_tu: bool) {
        if obu_type == ObuType::ClosedLoopKey {
            self.open_loop_refresh = None;
        } else if first_picture_in_tu && obu_type.is_regular_frame() {
            self.finish_open_loop();
        }
        self.allowed_frames = if !first_picture_in_tu
            && obu_type.is_regular_frame()
            && obu_type != ObuType::OpenLoopKey
        {
            self.open_loop_refresh_mask()
        } else {
            None
        };
    }

    fn note_frame(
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

    fn open_loop_refresh_mask(&self) -> Option<u32> {
        self.open_loop_refresh
            .as_ref()
            .map(|masks| masks.iter().fold(0, |combined, mask| combined | mask))
    }

    fn finish_open_loop(&mut self) {
        let Some(refreshed) = self.open_loop_refresh_mask() else {
            return;
        };
        self.open_loop_refresh = None;
        let bound = self.num_ref_frames.min(NUM_REF_FRAMES);
        for (index, slot) in self.slots[..bound].iter_mut().enumerate() {
            if (refreshed >> index) & 1 == 0
                && matches!(slot, SlotState::Valid(facts) if facts.long_term_id.is_none())
            {
                *slot = SlotState::ProvenInvalid;
            }
        }
    }
}

/// The § 7.23 reference-frame buffer state, tracked per extended layer.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReferenceStateTracker {
    /// Per extended layer, its `NUM_REF_FRAMES`-slot buffer. A layer with no entry has
    /// an all-[`SlotState::Unknown`] buffer (lazily allocated on first observation).
    layers: [Option<Box<LayerReferenceState>>; 32],
}

#[derive(Debug, Default)]
pub(crate) struct ReferenceStateScratch {
    valid: [bool; NUM_REF_FRAMES],
    order_hint: [u32; NUM_REF_FRAMES],
    width: [u32; NUM_REF_FRAMES],
    height: [u32; NUM_REF_FRAMES],
    base_q_idx: [u32; NUM_REF_FRAMES],
    chroma_ac_deltas: [[i32; 2]; NUM_REF_FRAMES],
    counter: [u32; NUM_REF_FRAMES],
    frame_is_inter: [bool; NUM_REF_FRAMES],
    long_term_id: [Option<u32>; NUM_REF_FRAMES],
    order_hint_lsbs: [u32; NUM_REF_FRAMES],
    implicit_output_frame: [bool; NUM_REF_FRAMES],
    immediate_output_frame: [bool; NUM_REF_FRAMES],
    lr_frame_filter_class_counts: [[u8; 3]; NUM_REF_FRAMES],
    mlayer_id: [u8; NUM_REF_FRAMES],
    tlayer_id: [u8; NUM_REF_FRAMES],
    num_total_refs: [u32; NUM_REF_FRAMES],
    saved_gm_order_hints: [SavedGlobalMotionOrderHints; NUM_REF_FRAMES],
    saved_gm_params: [SavedGlobalMotionParams; NUM_REF_FRAMES],
    allowed_frames: Option<u32>,
}

impl ReferenceStateScratch {
    fn view(&self) -> FrameReferenceStateView<'_> {
        FrameReferenceStateView::from_slots_with_base_q_idx(
            &self.valid,
            &self.order_hint,
            &self.width,
            &self.height,
            &self.base_q_idx,
        )
        .with_quantizer_delta_state(&self.chroma_ac_deltas)
        .with_primary_reference_state(&self.counter, &self.frame_is_inter)
        .with_long_term_id_state(&self.long_term_id)
        .with_lr_frame_filter_class_counts(&self.lr_frame_filter_class_counts)
        .with_mlayer_id_state(&self.mlayer_id)
        .with_tlayer_id_state(&self.tlayer_id)
        .with_global_motion_state(
            &self.num_total_refs,
            &self.saved_gm_order_hints,
            &self.saved_gm_params,
        )
        .with_single_layer_order_hint_state(
            &self.order_hint_lsbs,
            &self.implicit_output_frame,
            &self.immediate_output_frame,
        )
        .with_allowed_frames(self.allowed_frames)
    }
}

/// The grounded outcome of a completed frame for the § 7.23 update, derived by the
/// validator from the parsed frame-header core and the segmenter boundary.
///
/// The validator decides the kind from the parsed core (`refresh_frame_flags`,
/// `frame_type`, `frame_size`, `order_hint_lsb`, the CLK-reset condition) and the
/// segmenter's coded-frame boundary; this module only *applies* it. Anything the
/// validator cannot ground becomes [`FrameRefUpdate::PoisonAll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameRefUpdate {
    /// A CLK that starts a new CVS (`OBU_CLOSED_LOOP_KEY && FirstPictureInTU`): reset
    /// `RefValid[ i ] = 0` over `0..numRefFrames` (§ 5.18.2 :4449-4455), then apply this
    /// frame's own refresh mask per § 7.23 with the key-frame `first` rule.
    ClkReset {
        /// `NumRefFrames` from the active sequence header, bounding the reset loop.
        num_ref_frames: usize,
        /// This CLK's parsed `refresh_frame_flags` (the post-reset § 7.23 update).
        refresh_frame_flags: u32,
        /// The slot facts to store for the refreshed slots.
        facts: SlotFacts,
    },
    /// A non-CLK frame whose refresh mask, frame type, dims, and order hint were all
    /// parsed: apply the § 7.23 update with the key/switch `first` rule.
    Refresh {
        /// The parsed `refresh_frame_flags`.
        refresh_frame_flags: u32,
        /// `FrameType == KEY_FRAME || FrameType == SWITCH_FRAME` (the `first` rule).
        is_key_or_switch: bool,
        /// The slot facts to store for the refreshed slots.
        facts: SlotFacts,
    },
    /// A show-existing-frame: `refresh_frame_flags = 0` (§ 5.18.2 :4180), so § 7.23
    /// updates **no** slot. The buffer is unchanged.
    SefNoUpdate,
    /// The frame's refresh effect could not be grounded (incomplete bridge, truncated,
    /// Unknown-classed, or ambiguous-boundary frame): poison all slots, since the unknown
    /// mask could refresh any of them.
    PoisonAll,
}

impl ReferenceStateTracker {
    /// Applies a completed frame's § 7.23 update to its extended layer's buffer.
    ///
    /// Called at the **grounded decode point** of a frame (the segmenter's coded-frame
    /// boundary, with the no-trailing-delimiter end-of-bitstream flush), after the
    /// frame's facts are known and before any later frame's reference checks consult the
    /// buffer — matching § 7.23's "final step in decoding a frame" ordering.
    pub(crate) fn apply(&mut self, xlayer: ExtendedLayerId, update: &FrameRefUpdate) {
        let layer = self.layers[usize::from(xlayer.get())].get_or_insert_default();
        match *update {
            FrameRefUpdate::ClkReset {
                num_ref_frames,
                refresh_frame_flags,
                facts,
            } => {
                layer.clk_reset(num_ref_frames);
                layer.apply_refresh(refresh_frame_flags, true, facts);
            }
            FrameRefUpdate::Refresh {
                refresh_frame_flags,
                is_key_or_switch,
                facts,
            } => layer.apply_refresh(refresh_frame_flags, is_key_or_switch, facts),
            FrameRefUpdate::SefNoUpdate => {}
            FrameRefUpdate::PoisonAll => layer.poison_all(),
        }
    }

    pub(crate) fn prepare_for_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.prepare_for_frame(obu_type, first_picture_in_tu);
        }
    }

    pub(crate) fn note_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        refresh_frame_flags: u32,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.note_frame(mlayer, obu_type, first_picture_in_tu, refresh_frame_flags);
        }
    }

    /// Returns the modeled state of slot `idx` in `xlayer`'s buffer. A layer with no
    /// observed frames, or a slot index at or beyond `NUM_REF_FRAMES`, is
    /// [`SlotState::Unknown`] (an unestablished / out-of-range slot is never *proven*
    /// invalid, so a reference against it drops to silence rather than firing).
    pub(crate) fn slot(&self, xlayer: ExtendedLayerId, idx: usize) -> SlotState {
        self.layer_slots(xlayer)
            .get(idx)
            .copied()
            .unwrap_or(SlotState::Unknown)
    }

    /// The modeled slots for the layer, empty until a frame establishes its buffer.
    pub(crate) fn layer_slots(&self, xlayer: ExtendedLayerId) -> &[SlotState] {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .map_or(&[], |layer| layer.slots.as_slice())
    }

    /// The modeled `RefLongTermId[ idx ]` of slot `idx` in `xlayer`'s buffer, when the slot
    /// is **proven valid** (§ 7.23): `Some(Some(id))` for a long-term slot, `Some(None)` for
    /// a proven-valid non-long-term slot (the spec's `-1`). Returns `None` when the slot is
    /// `Unknown` or `ProvenInvalid` — the long-term id is then undecidable, so a dependent
    /// judgment must drop to silence (the Unknown invariant).
    #[expect(clippy::option_option)]
    pub(crate) fn slot_long_term_id(
        &self,
        xlayer: ExtendedLayerId,
        idx: usize,
    ) -> Option<Option<u32>> {
        match self.slot(xlayer, idx) {
            SlotState::Valid(facts) => Some(facts.long_term_id),
            SlotState::Unknown | SlotState::ProvenInvalid => None,
        }
    }

    /// Borrows `xlayer`'s `RefValid[]` / `RefOrderHint[]` / dims as the parallel slices a
    /// [`splot_core::headers::frame::FrameReferenceStateView`] threads into the parser,
    /// writing them into the caller-provided scratch buffers. Returns `None` when the
    /// layer has no buffer yet, or when any slot below `NumRefFrames` is `Unknown`: the
    /// § 5.18 reference loops read every such slot, so a parse against a partial buffer
    /// could read later syntax at wrong bit positions. The parser then stops.
    ///
    /// A `ProvenInvalid` slot (and an `Unknown` slot at or above `NumRefFrames`)
    /// contributes `RefValid[i] = false`; a `Valid` slot contributes `true` plus its stored
    /// facts. Width/height/order-hint for non-valid slots are filler `0` — the parser reads
    /// them only where `RefValid[i]` is `true` (the § 5.18 reference paths gate on
    /// `RefValid`).
    pub(crate) fn view_into<'a>(
        &self,
        xlayer: ExtendedLayerId,
        scratch: &'a mut ReferenceStateScratch,
    ) -> Option<FrameReferenceStateView<'a>> {
        let layer = self.layers[usize::from(xlayer.get())].as_deref()?;
        if layer.slots[..layer.num_ref_frames].contains(&SlotState::Unknown) {
            return None;
        }
        for (i, slot) in layer.slots.iter().enumerate() {
            match slot {
                SlotState::Valid(facts) => {
                    scratch.valid[i] = true;
                    scratch.order_hint[i] = facts.order_hint;
                    scratch.width[i] = facts.width;
                    scratch.height[i] = facts.height;
                    scratch.base_q_idx[i] = facts.base_q_idx;
                    scratch.chroma_ac_deltas[i] = [facts.delta_q_u_ac, facts.delta_q_v_ac];
                    scratch.counter[i] = layer.counters[i];
                    scratch.frame_is_inter[i] = facts.frame_type == FrameType::Inter;
                    scratch.long_term_id[i] = facts.long_term_id;
                    scratch.order_hint_lsbs[i] = facts.order_hint_lsb;
                    scratch.implicit_output_frame[i] = facts.implicit_output_frame;
                    scratch.immediate_output_frame[i] = facts.immediate_output_frame;
                    scratch.lr_frame_filter_class_counts[i] = facts.lr_frame_filter_class_counts;
                    scratch.mlayer_id[i] = facts.mlayer_id;
                    scratch.tlayer_id[i] = facts.tlayer_id;
                    (
                        scratch.num_total_refs[i],
                        scratch.saved_gm_order_hints[i],
                        scratch.saved_gm_params[i],
                    ) = facts.global_motion;
                }
                SlotState::Unknown | SlotState::ProvenInvalid => {
                    scratch.valid[i] = false;
                    scratch.order_hint[i] = 0;
                    scratch.width[i] = 0;
                    scratch.height[i] = 0;
                    scratch.base_q_idx[i] = 0;
                    scratch.chroma_ac_deltas[i] = [0; 2];
                    scratch.counter[i] = 0;
                    scratch.frame_is_inter[i] = false;
                    scratch.long_term_id[i] = None;
                    scratch.order_hint_lsbs[i] = 0;
                    scratch.implicit_output_frame[i] = false;
                    scratch.immediate_output_frame[i] = false;
                    scratch.lr_frame_filter_class_counts[i] = [0; 3];
                    scratch.mlayer_id[i] = 0;
                    scratch.tlayer_id[i] = 0;
                    (
                        scratch.num_total_refs[i],
                        scratch.saved_gm_order_hints[i],
                        scratch.saved_gm_params[i],
                    ) = IDENTITY_GLOBAL_MOTION;
                }
            }
        }
        scratch.allowed_frames = layer.allowed_frames;
        Some(scratch.view())
    }

    /// Whether no per-layer state has been observed yet.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.layers.iter().all(Option::is_none)
    }
}

/// Builds [`SlotFacts`] from a parsed frame's `OrderHint` LSB, dimensions, and
/// `LongTermId`, or `None` when any *required* fact is missing (the validator then
/// poisons rather than storing partial facts).
///
/// `long_term_id` is the parsed `LongTermId` (`< 0` is the spec's `-1` "not a long-term
/// frame" sentinel, mapped to `None`; `>= 0` is a KEY frame's `long_term_id_plus_1 - 1`).
/// A `None` for `long_term_id` (the frame's parse never reached the long-term field) is
/// treated as the `-1` sentinel — the slot is then modeled as not a long-term frame — so a
/// missing `LongTermId` does not poison: a frame's reference-state facts (order hint, dims)
/// can be fully grounded while its `LongTermId` defaults to "not long-term", which is the
/// only conformant value when `long_term_frame_id_bits == 0`.
pub(crate) fn slot_facts(
    order_hints: (Option<u32>, Option<u32>),
    dimensions: (Option<u32>, Option<u32>),
    base_q_idx: Option<u32>,
    quantizer_deltas: (Option<i32>, Option<i32>),
    output_flags: (Option<bool>, Option<bool>),
    frame_type: Option<FrameType>,
    long_term_id: Option<i32>,
) -> Option<SlotFacts> {
    Some(SlotFacts {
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
        global_motion: IDENTITY_GLOBAL_MOTION,
    })
}

/// The § 7.23 global-motion state of a frame with no references and identity warps.
const IDENTITY_GLOBAL_MOTION: (u32, SavedGlobalMotionOrderHints, SavedGlobalMotionParams) = (
    0,
    [0; REFS_PER_FRAME],
    [GlobalMotionRef::identity().gm_params; REFS_PER_FRAME],
);

/// Whether a `FrameType` is `KEY_FRAME` or `SWITCH_FRAME` for the § 7.23 `first`
/// RefValid rule (mirror :14100).
pub(crate) fn is_key_or_switch(frame_type: FrameType) -> bool {
    matches!(frame_type, FrameType::Key | FrameType::Switch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const XL: ExtendedLayerId = ExtendedLayerId::from_bits(0);
    const ML: EmbeddedLayerId = EmbeddedLayerId::from_bits(0);

    fn facts(order_hint: u32) -> SlotFacts {
        SlotFacts {
            order_hint,
            order_hint_lsb: order_hint,
            width: 320,
            height: 240,
            base_q_idx: 0,
            delta_q_u_ac: 0,
            delta_q_v_ac: 0,
            implicit_output_frame: false,
            immediate_output_frame: false,
            frame_type: FrameType::Key,
            long_term_id: None,
            lr_frame_filter_class_counts: [0; 3],
            mlayer_id: 0,
            tlayer_id: 0,
            global_motion: IDENTITY_GLOBAL_MOTION,
        }
    }

    /// A long-term-bearing slot fact with the given `RefLongTermId`.
    fn lt_facts(order_hint: u32, long_term_id: u32) -> SlotFacts {
        SlotFacts {
            long_term_id: Some(long_term_id),
            ..facts(order_hint)
        }
    }

    #[test]
    fn motion_field_eligibility_excludes_key_and_intra_only() {
        for (frame_type, expected) in [
            (FrameType::Key, false),
            (FrameType::IntraOnly, false),
            (FrameType::Inter, true),
            (FrameType::Switch, true),
        ] {
            let slot = SlotFacts {
                frame_type,
                ..facts(1)
            };
            assert_eq!(slot.is_motion_field_eligible_by_frame_type(), expected);
        }
    }

    #[test]
    fn fresh_layer_is_all_unknown() {
        let tracker = ReferenceStateTracker::default();
        assert!(tracker.is_empty());
        for i in 0..NUM_REF_FRAMES {
            assert_eq!(tracker.slot(XL, i), SlotState::Unknown);
        }
        assert_eq!(tracker.slot(XL, NUM_REF_FRAMES), SlotState::Unknown);
        assert_eq!(tracker.slot(XL, 999), SlotState::Unknown);
    }

    #[test]
    fn refresh_stores_facts_into_set_slots_only() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b101,
                is_key_or_switch: false,
                facts: facts(7),
            },
        );
        assert_eq!(tracker.slot(XL, 0), SlotState::Valid(facts(7)));
        assert_eq!(tracker.slot(XL, 1), SlotState::Unknown);
        assert_eq!(tracker.slot(XL, 2), SlotState::Valid(facts(7)));
        assert_eq!(tracker.slot(XL, 3), SlotState::Unknown);
    }

    #[test]
    fn key_switch_first_rule_validates_only_lowest_refreshed_slot() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b10_1010,
                is_key_or_switch: true,
                facts: facts(3),
            },
        );
        assert_eq!(tracker.slot(XL, 1), SlotState::Valid(facts(3)));
        assert_eq!(tracker.slot(XL, 3), SlotState::ProvenInvalid);
        assert_eq!(tracker.slot(XL, 5), SlotState::ProvenInvalid);
        assert_eq!(tracker.slot(XL, 0), SlotState::Unknown);
    }

    #[test]
    fn clk_reset_invalidates_then_refreshes() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1111,
                is_key_or_switch: false,
                facts: facts(1),
            },
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 0b1,
                facts: facts(9),
            },
        );
        assert_eq!(tracker.slot(XL, 0), SlotState::Valid(facts(9)));
        assert_eq!(tracker.slot(XL, 1), SlotState::ProvenInvalid);
        assert_eq!(tracker.slot(XL, 3), SlotState::ProvenInvalid);
    }

    #[test]
    fn clk_reset_with_all_frames_mask_validates_only_lowest() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 0xFFFF,
                facts: facts(0),
            },
        );
        assert_eq!(tracker.slot(XL, 0), SlotState::Valid(facts(0)));
        for i in 1..NUM_REF_FRAMES {
            assert_eq!(tracker.slot(XL, i), SlotState::ProvenInvalid);
        }
    }

    #[test]
    fn sef_does_not_update() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1,
                is_key_or_switch: false,
                facts: facts(5),
            },
        );
        tracker.apply(XL, &FrameRefUpdate::SefNoUpdate);
        assert_eq!(tracker.slot(XL, 0), SlotState::Valid(facts(5)));
    }

    #[test]
    fn poison_all_makes_every_slot_unknown() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0xFFFF,
                is_key_or_switch: false,
                facts: facts(2),
            },
        );
        tracker.apply(XL, &FrameRefUpdate::PoisonAll);
        for i in 0..NUM_REF_FRAMES {
            assert_eq!(tracker.slot(XL, i), SlotState::Unknown);
        }
    }

    #[test]
    fn layers_are_independent() {
        let mut tracker = ReferenceStateTracker::default();
        let xl1 = ExtendedLayerId::from_bits(1);
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1,
                is_key_or_switch: false,
                facts: facts(4),
            },
        );
        assert_eq!(tracker.slot(xl1, 0), SlotState::Unknown);
        assert_eq!(tracker.slot(XL, 0), SlotState::Valid(facts(4)));
    }

    #[test]
    fn view_into_reflects_slot_validity() {
        let mut tracker = ReferenceStateTracker::default();
        let saved_params = [[1, 2, 65_536, 3, 4, 65_536]; REFS_PER_FRAME];
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 0b1,
                facts: SlotFacts {
                    order_hint: 11,
                    order_hint_lsb: 11,
                    width: 64,
                    height: 48,
                    lr_frame_filter_class_counts: [3, 1, 0],
                    global_motion: (2, [11, 9, 0, 0, 0, 0, 0], saved_params),
                    ..facts(11)
                },
            },
        );
        let mut scratch = ReferenceStateScratch::default();
        let view = tracker.view_into(XL, &mut scratch).unwrap();
        assert_eq!(view.ref_num_total_refs.unwrap()[0], 2);
        assert_eq!(view.saved_global_motion_order_hints.unwrap()[0][1], 9);
        assert_eq!(view.saved_global_motion_params.unwrap()[0], saved_params);
        assert_eq!(view.ref_num_total_refs.unwrap()[1], 0);
        assert!(scratch.valid[0]);
        assert_eq!(scratch.order_hint[0], 11);
        assert_eq!(scratch.width[0], 64);
        assert_eq!(scratch.height[0], 48);
        assert_eq!(scratch.lr_frame_filter_class_counts[0], [3, 1, 0]);
        assert!(!scratch.valid[1]);
        assert!(!scratch.valid[8]);
        assert_eq!(scratch.lr_frame_filter_class_counts[1], [0; 3]);
        let absent = tracker.view_into(ExtendedLayerId::from_bits(2), &mut scratch);
        assert!(absent.is_none());
    }

    #[test]
    fn view_into_withholds_a_partially_unknown_buffer() {
        let mut tracker = ReferenceStateTracker::default();
        let mut scratch = ReferenceStateScratch::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1,
                is_key_or_switch: false,
                facts: facts(1),
            },
        );
        assert!(tracker.view_into(XL, &mut scratch).is_none());
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 0b1,
                facts: facts(2),
            },
        );
        assert!(tracker.view_into(XL, &mut scratch).is_some());
        tracker.apply(XL, &FrameRefUpdate::PoisonAll);
        assert!(tracker.view_into(XL, &mut scratch).is_none());
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1111_1110,
                is_key_or_switch: false,
                facts: facts(3),
            },
        );
        assert!(tracker.view_into(XL, &mut scratch).is_none());
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1,
                is_key_or_switch: false,
                facts: facts(4),
            },
        );
        assert!(tracker.view_into(XL, &mut scratch).is_some());
    }

    #[test]
    fn slot_facts_requires_order_hint_and_dims_but_not_long_term_id() {
        let complete = || {
            slot_facts(
                (Some(1), Some(1)),
                (Some(2), Some(3)),
                Some(4),
                (Some(0), Some(0)),
                (Some(false), Some(true)),
                Some(FrameType::Inter),
                Some(-1),
            )
        };
        assert!(complete().is_some());
        assert!(
            slot_facts(
                (None, Some(1)),
                (Some(2), Some(3)),
                Some(4),
                (Some(0), Some(0)),
                (Some(false), Some(true)),
                Some(FrameType::Inter),
                Some(-1),
            )
            .is_none()
        );
        assert_eq!(complete().unwrap().long_term_id, None);
        assert_eq!(
            slot_facts(
                (Some(1), Some(1)),
                (Some(2), Some(3)),
                Some(4),
                (Some(0), Some(0)),
                (Some(false), Some(true)),
                Some(FrameType::Inter),
                None,
            )
            .unwrap()
            .long_term_id,
            None
        );
        assert_eq!(
            slot_facts(
                (Some(1), Some(1)),
                (Some(2), Some(3)),
                Some(4),
                (Some(0), Some(0)),
                (Some(false), Some(true)),
                Some(FrameType::Inter),
                Some(4),
            )
            .unwrap()
            .long_term_id,
            Some(4)
        );
    }

    #[test]
    fn slot_long_term_id_reads_only_valid_slots() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b1,
                is_key_or_switch: false,
                facts: lt_facts(7, 5),
            },
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 0b100,
                is_key_or_switch: false,
                facts: facts(8),
            },
        );
        assert_eq!(tracker.slot_long_term_id(XL, 0), Some(Some(5)));
        assert_eq!(tracker.slot_long_term_id(XL, 2), Some(None));
        assert_eq!(tracker.slot_long_term_id(XL, 1), None);
    }

    #[test]
    fn is_key_or_switch_classifies_frame_types() {
        assert!(is_key_or_switch(FrameType::Key));
        assert!(is_key_or_switch(FrameType::Switch));
        assert!(!is_key_or_switch(FrameType::Inter));
        assert!(!is_key_or_switch(FrameType::IntraOnly));
    }

    #[test]
    fn olk_restricts_same_tu_allowed_frames_and_invalidates_at_first_regular_tu() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 1 << 0,
                facts: facts(1),
            },
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 1 << 3,
                is_key_or_switch: true,
                facts: lt_facts(2, 9),
            },
        );

        tracker.prepare_for_frame(XL, ObuType::OpenLoopKey, true);
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 1 << 1,
                is_key_or_switch: true,
                facts: facts(3),
            },
        );
        tracker.note_frame(XL, ML, ObuType::OpenLoopKey, true, 1 << 1);

        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, false);
        let mut scratch = ReferenceStateScratch::default();
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            Some(1 << 1)
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 1 << 4,
                is_key_or_switch: false,
                facts: facts(4),
            },
        );
        tracker.note_frame(XL, ML, ObuType::RegularTileGroup, false, 1 << 4);

        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, false);
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            Some((1 << 1) | (1 << 4))
        );

        tracker.prepare_for_frame(XL, ObuType::LeadingTileGroup, false);
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            None
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 1 << 2,
                is_key_or_switch: false,
                facts: facts(5),
            },
        );

        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, true);
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            None
        );
        assert_eq!(tracker.slot(XL, 0), SlotState::ProvenInvalid);
        assert!(matches!(tracker.slot(XL, 1), SlotState::Valid(_)));
        assert_eq!(tracker.slot(XL, 2), SlotState::ProvenInvalid);
        assert!(matches!(tracker.slot(XL, 3), SlotState::Valid(_)));
        assert!(matches!(tracker.slot(XL, 4), SlotState::Valid(_)));
    }

    #[test]
    fn clk_clears_open_loop_state_and_allowed_frames() {
        let mut tracker = ReferenceStateTracker::default();
        tracker.apply(
            XL,
            &FrameRefUpdate::ClkReset {
                num_ref_frames: 8,
                refresh_frame_flags: 1 << 0,
                facts: facts(1),
            },
        );
        tracker.apply(
            XL,
            &FrameRefUpdate::Refresh {
                refresh_frame_flags: 1 << 1,
                is_key_or_switch: true,
                facts: facts(2),
            },
        );
        tracker.note_frame(XL, ML, ObuType::OpenLoopKey, true, 1 << 1);

        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, false);
        let mut scratch = ReferenceStateScratch::default();
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            Some(1 << 1)
        );

        tracker.prepare_for_frame(XL, ObuType::ClosedLoopKey, true);
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            None
        );
        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, false);
        assert_eq!(
            tracker.view_into(XL, &mut scratch).unwrap().allowed_frames,
            None
        );
        tracker.prepare_for_frame(XL, ObuType::RegularTileGroup, true);
        assert!(matches!(tracker.slot(XL, 0), SlotState::Valid(_)));
    }

    proptest! {
        /// `apply` never panics on any update kind, and `slot` is always queryable.
        #[test]
        fn apply_never_panics(
            mask in any::<u32>(),
            is_kos in any::<bool>(),
            order_hint in any::<u32>(),
            width in any::<u32>(),
            height in any::<u32>(),
            num_ref in 0usize..=64,
            kind in 0u8..=3,
            xlayer_raw in 0u8..=31,
        ) {
            let mut tracker = ReferenceStateTracker::default();
            let xl = ExtendedLayerId::from_bits(xlayer_raw);
            let f = SlotFacts { order_hint, order_hint_lsb: order_hint, width, height, ..facts(order_hint) };
            let update = match kind {
                0 => FrameRefUpdate::ClkReset { num_ref_frames: num_ref, refresh_frame_flags: mask, facts: f },
                1 => FrameRefUpdate::Refresh { refresh_frame_flags: mask, is_key_or_switch: is_kos, facts: f },
                2 => FrameRefUpdate::SefNoUpdate,
                _ => FrameRefUpdate::PoisonAll,
            };
            tracker.apply(xl, &update);
            for i in 0..(NUM_REF_FRAMES + 4) {
                let _ = tracker.slot(xl, i);
            }
        }

        /// Refresh invariant: a non-key/switch refresh leaves exactly the set-bit slots
        /// valid (with the stored facts) and the others unchanged from Unknown.
        #[test]
        fn refresh_validates_exactly_set_bits(mask in any::<u16>()) {
            let mut tracker = ReferenceStateTracker::default();
            let f = SlotFacts { width: 2, height: 3, ..facts(1) };
            tracker.apply(
                XL,
                &FrameRefUpdate::Refresh {
                    refresh_frame_flags: u32::from(mask),
                    is_key_or_switch: false,
                    facts: f,
                },
            );
            for i in 0..NUM_REF_FRAMES {
                let expected = if (mask >> i) & 1 == 1 {
                    SlotState::Valid(f)
                } else {
                    SlotState::Unknown
                };
                prop_assert_eq!(tracker.slot(XL, i), expected);
            }
        }

        /// PoisonAll always wins: after it, every slot is Unknown regardless of prior state.
        #[test]
        fn poison_all_dominates(mask in any::<u32>(), is_kos in any::<bool>()) {
            let mut tracker = ReferenceStateTracker::default();
            tracker.apply(
                XL,
                &FrameRefUpdate::Refresh {
                    refresh_frame_flags: mask,
                    is_key_or_switch: is_kos,
                    facts: SlotFacts { width: 9, height: 9, ..facts(9) },
                },
            );
            tracker.apply(XL, &FrameRefUpdate::PoisonAll);
            for i in 0..NUM_REF_FRAMES {
                prop_assert_eq!(tracker.slot(XL, i), SlotState::Unknown);
            }
        }
    }
}
