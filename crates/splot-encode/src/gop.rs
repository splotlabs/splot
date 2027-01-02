// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference structure: the coding order, frame types, order hints,
//! refreshed reference slots and show-existing frames of the stream, and the
//! frame header and OBUs each coded frame gives.
//!
//! The first frame and scene cuts use closed-loop keys. A cut less than
//! [`GopPlanner::min_key_distance`] after a key frame is an intra-only frame
//! instead, or a plain inter frame with temporal layers. No mini-GOP crosses the
//! start of a scene, and no frame but a switch frame references one before it.
//! With `open_loop_key` set to N, every Nth periodic key opens its mini-GOP as
//! a hidden frame (§ 7.4.4). Explicit output pairs it with one regular frame
//! (§ 6.17.2).
//! The preset sets the maximum mini-GOP size between key frames.
//! A mini-GOP codes its last frame first, then the middle frame of
//! each open span, recursively. A frame coded before frames that precede it in
//! display order is hidden, and a show-existing frame outputs it once those
//! frames are out; every other frame is shown when coded. So size 1 is IPPP,
//! and size 4 codes `4 2 1 [2] 3 [4]` (brackets are show-existing frames).
//!
//! A temporal unit holds the hidden frames coded since the last output and
//! one output: a shown frame or a show-existing frame (§ 7.3.3, § 7.3.4,
//! § 7.3.6). A closed-loop key refreshes every slot and keeps only slot 0 valid
//! (§ 7.23). Shown frames above layer 0 can refresh slots for repeats,
//! explicit open-loop output or the shown reference that § 5.18.2 needs
//! within half the order-hint window. Frames through the next slot update
//! read the same references and can code in parallel.
//! A refresh selects an empty slot first, then the one
//! with the oldest display index that no show-existing frame waits for,
//! other than the newest frame shown when coded, which the § 5.18.2
//! derivation reads (mini-GOPs of 16 and more fill every slot). The
//! § 7.7 implicit reference map ranks the valid slots by display distance and
//! `base_q_idx`, so at one quantizer the closest frames rank first.
//!
//! An inter frame starts from the saved CDFs of its primary reference
//! (§ 5.18.2), picked among the references whose layer is not above the
//! frame's own: the closest layer, then an inter frame over the key frame,
//! then the closest in display order, then the lower slot.
//!
//! Encoder policy: a hidden frame is shown by a show-existing frame with
//! `derive_sef_order_hint = 1`, or with the preset's `implicit_output` codes
//! `implicit_output_frame` in a temporal unit of its own; with the preset's
//! `sef_repeat` mini-GOPs count coded frames only and each repeat is a
//! temporal unit with a show-existing frame of its source's slot and an
//! explicit `sef_order_hint`, right after its source is output; motion
//! vectors are eighth-pel when the preset refines to eighth samples at the
//! frame's quantizer, else quarter-pel.

use core::num::NonZeroU32;
use core::range::Range;

use splot_core::types::{EmbeddedLayerId, TemporalLayerId};

use crate::error::{Error, Result};
use crate::rate_control::FrameType;

/// `NUM_REF_FRAMES` (§ 3): the most slots a sequence can code.
const MAX_REF_SLOTS: usize = 16;
/// `NumRefFrames` of a sequence with `explicit_num_ref_frames = 0`.
const DEFAULT_REF_SLOTS: usize = 8;
/// Default `OrderHintBits` (§ 5.4.6): half the window is `128`.
const DEFAULT_ORDER_HINT_BITS: u8 = 8;

/// See [`GopPlanner::min_key_distance`].
const MIN_KEY_DISTANCE: u64 = 16;

/// The plan of one coded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GopFrame {
    /// Zero-based coding-order index.
    pub(crate) frame_index: u64,
    /// Zero-based input (display) index.
    pub(crate) display_index: u64,
    /// Frame type.
    pub(crate) frame_type: FrameType,
    /// `OrderHint`: the distance from the last key frame, or from the anchor
    /// of the last restricted switch frame after it.
    pub(crate) order_hint: u32,
    /// `immediate_output_frame`; a hidden frame waits for a show-existing frame.
    pub(crate) show_frame: bool,
    /// Depth in the mini-GOP hierarchy: `0` for key frames and the last frame
    /// of each mini-GOP, one more per bisection.
    pub(crate) layer: u8,
    /// `obu_tlayer_id` (§ 5.2.2): `layer`, at most the planner's
    /// `max_tlayer_id`.
    pub(crate) tlayer: TemporalLayerId,
    /// `obu_mlayer_id` (§ 5.2.2): `0` for the base layer, `1` for the
    /// embedded quality refinement layer.
    pub(crate) mlayer: EmbeddedLayerId,
    /// `refresh_frame_flags`.
    pub(crate) refresh_frame_flags: u32,
    /// The slots of the frames that it may reference: all that hold a frame of
    /// its scene when it is coded, or those of
    /// [`GopPlanner::with_free_siblings`] among them. The first frame of a
    /// scene may reference the scene before it.
    pub(crate) ref_slots: u32,
    /// Another slot holds a frame too, so the frame codes its reference map.
    pub(crate) explicit_map: bool,
    /// The slot whose saved CDFs the frame starts from; `None` for key frames.
    pub(crate) primary_slot: Option<u32>,
    /// The frame starts its temporal unit, after the temporal delimiter.
    pub(crate) opens_temporal_unit: bool,
    /// The frame finishes its temporal unit, so the encoder emits a packet.
    pub(crate) closes_temporal_unit: bool,
    /// An inter-type frame coded as `INTRA_ONLY_FRAME` (§ 5.18.2): intra
    /// blocks, `PRIMARY_REF_NONE`, and the slots it does not refresh keep
    /// their frames.
    pub(crate) intra_only: bool,
    /// `implicit_output_frame`: a hidden frame the decoder outputs by order
    /// hint, in a temporal unit of its own (§ 7.3.3, § 7.3.6).
    pub(crate) implicit_output: bool,
    /// A key frame coded as `OBU_OPEN_LOOP_KEY` (§ 7.4.4): hidden, it
    /// refreshes one slot and the other slots keep their frames.
    pub(crate) open_loop: bool,
    /// A frame of the mini-GOP of an open-loop key frame that precedes it in
    /// display order, coded with a leading OBU type (§ 7.4.4).
    pub(crate) leading: bool,
    /// A layer-0 inter frame coded as a `SWITCH_FRAME` (§ 5.18.2).
    pub(crate) switch: Option<SwitchKind>,
    /// The display indices of its scene: from a scene cut or a closed-loop key
    /// frame up to the next one that is known when the frame is planned.
    pub(crate) scene: Range<u64>,
    /// The slots of stored leaves that it does not reference but waits for:
    /// `OrderHint` counts from the newest shown frame in any slot (§ 5.18.2).
    pub(crate) hint_slots: u32,
}

impl GopFrame {
    /// Whether it has intra blocks only.
    pub(crate) const fn is_intra(&self) -> bool {
        matches!(self.frame_type, FrameType::Key) || self.intra_only
    }

    /// Whether it is the first frame of its scene in display order.
    pub(crate) fn starts_scene(&self) -> bool {
        self.display_index == self.scene.start
    }

    pub(crate) fn is_random_access(&self) -> bool {
        self.frame_type == FrameType::Key || self.switch == Some(SwitchKind::Ras)
    }

    fn first_refresh_slot(&self) -> Option<u32> {
        (self.refresh_frame_flags != 0).then(|| self.refresh_frame_flags.trailing_zeros())
    }
}

/// The OBU type of a switch frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchKind {
    /// `OBU_SWITCH` over the default references; it refreshes one slot.
    Switch,
    /// `OBU_RAS_FRAME` (§ 7.4.5) that references only the key frame, by its
    /// long-term id; after it only its own slot and the key frame's stay
    /// valid.
    Ras,
    /// `OBU_SWITCH` with `restricted_prediction_switch = 1`: every held slot
    /// becomes a restricted reference (`RESTRICTED_OH`) whose samples alone
    /// later frames may read, and `OrderHint` restarts at the frame before
    /// its mini-GOP.
    Restricted,
}

impl SwitchKind {
    /// Parses a `PresetParams::switch_type` value (`0..=2`).
    pub(crate) fn from_preset(switch_type: u8) -> Result<Self> {
        match switch_type {
            0 => Ok(Self::Switch),
            1 => Ok(Self::Ras),
            2 => Ok(Self::Restricted),
            _ => Err(Error::Unsupported {
                what: "switch_type",
            }),
        }
    }
}

/// Output and OBU-type flags for a show-existing frame step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShowExistingFlags {
    /// Code `OBU_LEADING_SEF` instead of `OBU_REGULAR_SEF`.
    pub(crate) leading: bool,
    /// Start a new temporal unit with a leading `OBU_TEMPORAL_DELIMITER`.
    pub(crate) opens_temporal_unit: bool,
}

impl ShowExistingFlags {
    /// Standalone regular show-existing frame opening a new temporal unit.
    #[cfg(test)]
    pub(crate) const REGULAR: Self = Self {
        leading: false,
        opens_temporal_unit: true,
    };
}

/// One step of the coding order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GopStep {
    /// Code a frame.
    Code(GopFrame),
    /// Output the frame in `slot` as `display_index`: a hidden frame with
    /// `derive_sef_order_hint = 1`, or, with `order_hint`, a repeat of a
    /// shown frame with that `sef_order_hint`. Starts its temporal unit when
    /// `opens_temporal_unit` is set; otherwise closes the temporal unit opened
    /// by preceding repacked hidden frames (§ 7.3.6).
    ShowExisting {
        slot: u32,
        display_index: u64,
        order_hint: Option<u32>,
        /// `OBU_LEADING_SEF`: it outputs a leading frame.
        leading: bool,
        /// Whether this show-existing frame opens a new temporal unit.
        opens_temporal_unit: bool,
    },
}

impl GopStep {
    /// The display index of the frame this step outputs; the output closes
    /// the temporal unit.
    pub(crate) fn output(&self) -> Option<u64> {
        match *self {
            Self::Code(frame) => frame.closes_temporal_unit.then_some(frame.display_index),
            Self::ShowExisting { display_index, .. } => Some(display_index),
        }
    }

    /// The display index of the frame this step codes or outputs.
    pub(crate) fn display_index(&self) -> u64 {
        match *self {
            Self::Code(GopFrame { display_index, .. })
            | Self::ShowExisting { display_index, .. } => display_index,
        }
    }

    /// Whether this step codes a frame that refreshes a slot.
    pub(crate) fn refreshes(&self) -> bool {
        matches!(self, Self::Code(frame) if frame.refresh_frame_flags != 0)
    }

    /// Whether this step codes a base or key frame.
    pub(crate) fn is_base(&self) -> bool {
        matches!(self, Self::Code(frame) if frame.layer == 0)
    }
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    display_index: u64,
    layer: u8,
    awaiting_show: bool,
    shown: bool,
    /// `RefOrderHint` is `RESTRICTED_OH`: no primary reference, and no
    /// input of the § 5.18.2 `OrderHint` derivation.
    restricted: bool,
}

/// What the frame after [`SceneChange::flash`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeKind {
    /// It starts a scene.
    Cut,
    /// It continues the scene before the flash. It starts a scene only when one
    /// has started in the flash.
    Return,
    /// It continues a fade.
    Fade,
}

/// A change of the scene between input frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SceneChange {
    /// The frames that belong to neither side, such as a flash: no scene starts
    /// at one of them, and no mini-GOP ends at one, because the frames around it
    /// predict badly from it.
    pub(crate) flash: Range<u64>,
    pub(crate) kind: ChangeKind,
    /// The input frame that shows this change.
    pub(crate) shown_by: u64,
}

/// Plans key frames and mini-GOPs over the input frames.
#[derive(Debug, Clone)]
pub(crate) struct GopPlanner {
    keyint: u64,
    mini_gop_size: u64,
    /// See [`Self::set_mini_gop_limit`].
    mini_gop_limit: u64,
    /// [`crate::preset::PresetParams::reference_layers`].
    reference_layers: u8,
    slots: [Option<Slot>; MAX_REF_SLOTS],
    /// `NumRefFrames`: the first slots the planner uses.
    ref_slots: usize,
    next_display: u64,
    next_frame: u64,
    /// First display index of the current coded video sequence.
    start_display: u64,
    key_display: u64,
    /// The display index of `OrderHint` 0.
    hint_base: u64,
    /// Display index of the next key frame `keyint` frames after the last one.
    scheduled_key: u64,
    /// The scene of the last planned frame, see [`GopFrame::scene`]; its end is
    /// not used.
    scene: Range<u64>,
    /// Requested key frames not planned yet, ascending.
    requested_keys: Vec<u64>,
    /// The changes of the scene that end at a frame not planned yet.
    scene_changes: Vec<SceneChange>,
    /// See [`Self::set_window`].
    window_end: u64,
    after_output: bool,
    /// Every this many mini-GOPs code their first frame intra-only; `0` never.
    intra_only: u64,
    /// Mini-GOPs planned since the start.
    mini_gops: u64,
    /// The next layer-0 inter frame is coded intra-only.
    intra_only_next: bool,
    /// Hidden frames code `implicit_output_frame` in place of a show-existing
    /// frame.
    implicit_output: bool,
    /// Input frames equal to the frame before them are shown again from its
    /// slot in place of being coded.
    sef_repeat: bool,
    /// Repeated input frames not planned yet, ascending.
    repeats: Vec<u64>,
    /// The last repeat [`Self::repeat`] took and the coded frame it repeats.
    last_repeat: Option<(u64, u64)>,
    /// Every this many periodic key frames are open-loop key frames; `0` never.
    open_loop_key: u64,
    /// Periodic key frames planned since the start.
    periodic_keys: u64,
    /// The display index of the open-loop key frame of the mini-GOP being
    /// planned.
    open_loop_display: Option<u64>,
    /// Every this many mini-GOPs code their layer-0 frame as a switch frame;
    /// `0` never.
    switch_frames: u64,
    /// The OBU type of the switch frames; with RAS frames no frame
    /// refreshes the key frame's slot.
    switch_kind: SwitchKind,
    /// The next layer-0 inter frame is a switch frame.
    switch_next: bool,
    /// `max_tlayer_id`: the highest temporal layer a frame takes.
    max_tlayer_id: u8,
    /// See [`Self::with_min_keyint`].
    min_keyint: Option<NonZeroU32>,
    /// `OrderHintBits` (`1..=16`) of the sequence (§ 5.4.6).
    order_hint_bits: u8,
    /// Deferred show-existing output when repacking hidden frames into
    /// lower-or-equal-layer temporal units (`max_tlayer_id > 0 && !implicit_output`,
    /// § 7.3.6).
    pending_sef: Option<PendingSef>,
    /// Embedded quality layers per temporal unit (`1` or `2`).
    embedded_layers: u8,
    /// Backward reference update (`enable_bru`): inter frames update slot 0 in place.
    bru: bool,
    adapt_ref_layers: bool,
    /// See [`Self::with_free_siblings`].
    free_siblings: bool,
    /// Enable cyclic 4-frame hierarchy when `mini_gop_size == 1`.
    low_delay_hierarchy: bool,
}

struct DisplayOrder {
    first: u64,
    last: u64,
    coded: Vec<u64>,
    reference_layers: u8,
}

impl DisplayOrder {
    fn len(&self) -> usize {
        if self.coded.is_empty() {
            (self.last - self.first + 1) as usize
        } else {
            self.coded.len()
        }
    }

    fn display(&self, index: usize) -> u64 {
        if self.coded.is_empty() {
            self.first + index as u64
        } else {
            self.coded.get(index).copied().unwrap_or(self.last + 1)
        }
    }
}

impl GopPlanner {
    /// A planner with key frames every `keyint` frames and mini-GOPs of
    /// `mini_gop_size` frames (`0` counts as `1`).
    pub(crate) fn new(keyint: NonZeroU32, mini_gop_size: u8) -> Self {
        Self {
            keyint: u64::from(keyint.get()),
            mini_gop_size: u64::from(mini_gop_size.max(1)),
            mini_gop_limit: u64::MAX,
            reference_layers: u8::MAX,
            slots: [None; MAX_REF_SLOTS],
            ref_slots: DEFAULT_REF_SLOTS,
            next_display: 0,
            next_frame: 0,
            start_display: 0,
            key_display: 0,
            hint_base: 0,
            scheduled_key: 0,
            scene: Range::default(),
            requested_keys: Vec::new(),
            scene_changes: Vec::new(),
            window_end: 0,
            after_output: true,
            intra_only: 0,
            mini_gops: 0,
            intra_only_next: false,
            implicit_output: false,
            sef_repeat: false,
            repeats: Vec::new(),
            last_repeat: None,
            open_loop_key: 0,
            periodic_keys: 0,
            open_loop_display: None,
            max_tlayer_id: 0,
            min_keyint: None,
            order_hint_bits: DEFAULT_ORDER_HINT_BITS,
            pending_sef: None,
            embedded_layers: 1,
            bru: false,
            adapt_ref_layers: false,
            free_siblings: false,
            switch_frames: 0,
            switch_kind: SwitchKind::Switch,
            switch_next: false,
            low_delay_hierarchy: true,
        }
    }

    /// Enables or disables the cyclic 4-frame hierarchy in low-delay mode
    /// (`mini_gop_size == 1`).
    pub(crate) fn with_low_delay_hierarchy(self, low_delay_hierarchy: bool) -> Self {
        Self {
            low_delay_hierarchy,
            ..self
        }
    }

    /// The planner whose frames more than `reference_layers` layers below the
    /// base refresh no slot; `u8::MAX` sets no limit.
    pub(crate) fn with_reference_layers(self, reference_layers: u8) -> Self {
        Self {
            reference_layers,
            ..self
        }
    }

    pub(crate) fn with_adapt_ref_layers(self, adapt_ref_layers: bool) -> Self {
        Self {
            adapt_ref_layers,
            ..self
        }
    }

    /// The planner whose frames reference only the lower layers of their
    /// mini-GOP and the mini-GOPs before it, and whose base frames reference
    /// only base frames. So the frames of a layer do not wait for each other, and
    /// a mini-GOP starts after the base frame of the one before it. Once no slot
    /// holds the key frame, the last two base frames stay in the slots longer
    /// than the upper layers.
    pub(crate) fn with_free_siblings(self, free_siblings: bool) -> Self {
        Self {
            free_siblings,
            ..self
        }
    }

    /// Enables backward reference update: inter frames refresh slot 0 in place
    /// so `refresh_frame_flags & (1 << ref_frame_idx[bru_ref]) != 0` (§ 6.18.2).
    pub(crate) fn with_bru(self, bru: bool) -> Self {
        Self { bru, ..self }
    }

    /// The planner starting a new coded video sequence at coding index
    /// `next_frame` and input display index `start_display` (with
    /// `OrderHint` 0 at `start_display`).
    #[cold]
    #[inline(never)]
    pub(crate) fn with_start(self, next_frame: u64, start_display: u64) -> Self {
        Self {
            next_display: start_display,
            next_frame,
            start_display,
            key_display: start_display,
            hint_base: start_display,
            scheduled_key: start_display,
            ..self
        }
    }

    /// Coding-order index of the next frame to be planned.
    pub(crate) const fn next_frame(&self) -> u64 {
        self.next_frame
    }

    /// The planner over a sequence with `OrderHintBits = bits` (`1..=16`).
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] when `bits` is outside `1..=16`.
    pub(crate) fn with_order_hint_bits(self, bits: u8) -> Result<Self> {
        if !(1..=16).contains(&bits) {
            return Err(Error::Unsupported {
                what: "order_hint_bits outside 1..=16 (§ 5.4.6)",
            });
        }
        Ok(Self {
            order_hint_bits: bits,
            ..self
        })
    }

    /// Half the order-hint window (`1 << (OrderHintBits - 1)`, § 5.18.2).
    const fn half_order_hint_window(&self) -> u64 {
        1u64 << (self.order_hint_bits - 1)
    }

    /// The planner that codes the layer-0 frame of every `every`th mini-GOP,
    /// other than one of an open-loop key frame, as a switch frame of
    /// `switch_kind`; `0` never codes one. Such a mini-GOP codes no
    /// intra-only frame.
    pub(crate) fn with_switch_frames(self, every: u8, switch_kind: SwitchKind) -> Self {
        Self {
            switch_frames: u64::from(every),
            switch_kind,
            ..self
        }
    }

    /// The planner whose frames take temporal layer `min(layer,
    /// max_tlayer_id)`. A frame refreshes only an empty slot or a slot of its
    /// own or a higher temporal layer, so a decoder that drops the higher
    /// layers finds every slot the frames it keeps may read in the same state,
    /// as § 6.4.1 requires of the order hint and the reference map.
    pub(crate) fn with_max_tlayer_id(self, max_tlayer_id: u8) -> Self {
        Self {
            max_tlayer_id,
            ..self
        }
    }

    /// The planner whose scene cuts start a key frame at least `min_keyint` frames
    /// after the last one, `None` for the default.
    pub(crate) fn with_min_keyint(self, min_keyint: Option<NonZeroU32>) -> Self {
        Self { min_keyint, ..self }
    }

    /// The planner that codes `embedded_layers` (`1` or `2`) quality layers
    /// per temporal unit with disjoint reference slot pools.
    pub(crate) fn with_embedded_layers(self, embedded_layers: u8) -> Self {
        Self {
            embedded_layers: embedded_layers.clamp(1, 2),
            ..self
        }
    }

    fn tlayer(&self, layer: u8) -> u8 {
        layer.min(self.max_tlayer_id)
    }

    /// The planner that codes every `every`th periodic key frame, `keyint`
    /// frames after the key frame before it, as an open-loop key frame: the
    /// hidden layer-0 frame of its mini-GOP. Scene cuts and keys without
    /// preceding pictures in the group stay closed-loop. Zero disables OLK.
    pub(crate) fn with_open_loop_key(self, every: u8) -> Self {
        Self {
            open_loop_key: u64::from(every),
            ..self
        }
    }

    /// Whether the next scheduled key frame is an open-loop key frame: a
    /// periodic one that no other key frame comes before or at.
    fn open_loop_next(&self) -> bool {
        self.open_loop_key > 0
            && self.scheduled_key > self.start_display
            && self.early_key().is_none_or(|key| key > self.scheduled_key)
            && (self.periodic_keys + 1).is_multiple_of(self.open_loop_key)
    }

    /// The planner that shows input frames equal to the frame before them
    /// again (see [`Self::repeat`]).
    pub(crate) fn with_sef_repeat(self, sef_repeat: bool) -> Self {
        Self { sef_repeat, ..self }
    }

    /// Deferred show-existing slot waiting to be flushed at the next emit point.
    pub(crate) fn pending_sef_slot(&self) -> Option<u32> {
        self.pending_sef.map(|sef| sef.slot)
    }

    /// Whether the planner takes repeats.
    pub(crate) fn sef_repeat(&self) -> bool {
        self.sef_repeat
    }

    /// Shows input frame `display_index`, equal to the frame before it, with
    /// a show-existing frame of the slot that holds that frame, unless it is
    /// a key frame. A run of repeats stops so that the next coded frame stays
    /// within half the order-hint window of the frame it repeats (§ 5.18.2
    /// `get_disp_order_hint`); the frame after the run is coded. Repeats come
    /// in display order.
    pub(crate) fn repeat(&mut self, display_index: u64) {
        let Some(previous) = display_index.checked_sub(1) else {
            return;
        };
        let source = match self.last_repeat {
            Some((repeat, source)) if repeat == previous => source,
            _ => previous,
        };
        if self.sef_repeat
            && display_index >= self.next_display
            && self.repeats.last().is_none_or(|&last| display_index > last)
            && display_index - source + self.mini_gop_size <= self.half_order_hint_window()
        {
            self.repeats.push(display_index);
            self.last_repeat = Some((display_index, source));
        }
    }

    /// The planner that codes the first frame of every `every`th mini-GOP as
    /// an intra-only frame; `0` never does.
    pub(crate) fn with_intra_only(self, every: u8) -> Self {
        Self {
            intra_only: u64::from(every),
            ..self
        }
    }

    /// The planner whose hidden frames code `implicit_output_frame`.
    pub(crate) fn with_implicit_output(self, implicit_output: bool) -> Self {
        Self {
            implicit_output,
            ..self
        }
    }

    /// The planner over `NumRefFrames = slots`, `1..=16`.
    pub(crate) fn with_ref_slots(self, slots: u8) -> Self {
        Self {
            ref_slots: usize::from(slots).clamp(1, MAX_REF_SLOTS),
            ..self
        }
    }

    /// The most coded frames of a mini-GOP.
    pub(crate) fn mini_gop_size(&self) -> usize {
        usize::try_from(self.mini_gop_size).unwrap_or(usize::MAX)
    }

    /// The display index of the first frame the next [`Self::plan`] takes.
    pub(crate) fn next_display(&self) -> u64 {
        self.next_display
    }

    /// Takes a change of the scene into account from the next plan on, unless the
    /// frame after its flash is planned already.
    pub(crate) fn add_scene_change(&mut self, change: SceneChange) {
        if change.flash.end >= self.next_display {
            self.scene_changes.push(change);
        }
    }

    /// Lets the next plans read `frames` input frames. A cut that only a later
    /// frame shows to be none does count, whether the caller has sent that frame
    /// or not.
    pub(crate) fn set_window(&mut self, frames: usize) {
        let next = self.next_display;
        self.window_end = (next + frames as u64).saturating_sub(1);
    }

    /// Keeps the mini-GOPs of the next plans to `frames` frames, for a decoder buffer
    /// that holds no more.
    pub(crate) fn set_mini_gop_limit(&mut self, frames: u8) {
        self.mini_gop_limit = u64::from(frames.max(1));
    }

    /// The coded frames of the longest mini-GOP that the next plan can have.
    fn longest_plan(&self) -> u64 {
        self.mini_gop_size.min(self.mini_gop_limit)
    }

    /// The input frames that the next plan reads, see [`Self::set_window`].
    pub(crate) fn window(&self) -> usize {
        let frames = (self.window_end + 1).saturating_sub(self.next_display);
        usize::try_from(frames).unwrap_or(usize::MAX)
    }

    /// The cuts, the other changes of the scene that the window shows, and whether
    /// the scene of the last planned frame is from before the change.
    fn scene_changes(&self) -> impl Iterator<Item = (&SceneChange, bool)> {
        let shown =
            |change: &&SceneChange| change.shown_by <= self.window_end.max(change.flash.start);
        let shown = self.scene_changes.iter().filter(shown);
        shown.map(|change| (change, self.scene.start < change.flash.start))
    }

    fn is_in_flash(&self, display_index: u64) -> bool {
        self.scene_changes()
            .any(|(change, is_new)| is_new && change.flash.contains(&display_index))
    }

    /// The first scene cut from `display_index` on.
    fn cut_from(&self, display_index: u64) -> Option<u64> {
        self.scene_changes()
            .filter(|&(change, is_new)| match change.kind {
                ChangeKind::Cut => is_new,
                ChangeKind::Return => !is_new,
                ChangeKind::Fade => false,
            })
            .map(|(change, _)| change.flash.end)
            .filter(|&cut| cut >= display_index && !self.is_in_flash(cut))
            .min()
    }

    pub(crate) fn is_scene_cut(&self, display_index: u64) -> bool {
        display_index > self.start_display && self.cut_from(display_index) == Some(display_index)
    }

    /// The fewest frames from a key frame to the key frame of a scene cut. With
    /// temporal layers only a key frame can start a scene, so none is too near by
    /// default.
    fn min_key_distance(&self) -> u64 {
        let distance = match self.min_keyint {
            Some(min_keyint) => min_keyint.get().into(),
            None if self.max_tlayer_id > 0 => 1,
            None => MIN_KEY_DISTANCE,
        };
        distance.min(self.keyint)
    }

    /// The first requested key frame after the key frame `key`, or the first
    /// scene cut that is not too near to it.
    fn key_after(&self, key: u64) -> Option<u64> {
        let first = key + self.min_key_distance();
        let requested = self.requested_keys.iter().copied();
        let requested = requested.filter(|&frame| frame > key);
        requested.chain(self.cut_from(first)).min()
    }

    /// The next key frame that is not a periodic one.
    fn early_key(&self) -> Option<u64> {
        self.key_after(self.scheduled_key.saturating_sub(self.keyint))
    }

    /// The first scene cut or key frame from `display_index` on. With temporal
    /// layers a scene starts only at a key frame, which empties the slots that the
    /// frames of the higher layers may not take from the scene before.
    fn next_scene(&self, display_index: u64) -> u64 {
        let key = self.next_key();
        if self.max_tlayer_id > 0 {
            return key;
        }
        self.cut_from(display_index).map_or(key, |cut| cut.min(key))
    }

    /// Whether the next frame is a scene cut or a closed-loop key frame.
    pub(crate) fn starts_scene(&self) -> bool {
        self.next_scene(self.next_display) == self.next_display
    }

    /// Whether the scene of the next frame goes on up to an open-loop key frame.
    fn reaches_open_loop_key(&self) -> bool {
        self.open_loop_next() && self.next_scene(self.next_display + 1) == self.scheduled_key
    }

    /// The length of the next mini-GOP in place of `len`, halved until it does
    /// not end in a flash. A mini-GOP in one flash, with repeats or up to an
    /// open-loop key frame keeps its length.
    pub(crate) fn len_off_flash(&self, len: usize) -> usize {
        let ends_in_flash = |len: usize| {
            let last = self.next_display + len as u64 - 1;
            !self.sef_repeat && last < self.next_key() && self.is_in_flash(last)
        };
        let mut lens = core::iter::successors(Some(len), |&len| (len > 1).then_some(len / 2));
        lens.find(|&len| !ends_in_flash(len)).unwrap_or(len)
    }

    /// Makes the last input frame, `display_index`, a closed-loop key frame,
    /// also in place of a periodic open-loop one.
    pub(crate) fn request_key(&mut self, display_index: u64) {
        self.requested_keys.push(display_index);
    }

    /// The most frames that must follow an input frame before
    /// [`Self::next_len`] plans its output, when a plan starts with
    /// `lookahead` queued frames.
    pub(crate) fn max_delay(&self, lookahead: u64) -> u64 {
        let repeats = if self.sef_repeat && self.mini_gop_size > 1 {
            (self.half_order_hint_window() << u8::from(self.repack_hidden())).min(self.keyint)
        } else {
            0
        };
        lookahead.max(repeats).max(1) - 1 + u64::from(self.repack_hidden())
    }

    /// The most outputs that come before another output in coding order and
    /// after it in display order.
    pub(crate) fn reorder_depth(&self) -> u32 {
        if self.implicit_output {
            let limit = u32::from(self.reference_layers) + 1;
            self.mini_gop_size.ilog2().min(limit)
        } else {
            0
        }
    }

    /// The display index of the next key frame.
    pub(crate) fn next_key(&self) -> u64 {
        self.early_key()
            .map_or(self.scheduled_key, |key| key.min(self.scheduled_key))
    }

    /// The next key known to this window. A request outside the lookahead
    /// must not change the rate plan when the caller queues more frames.
    pub(crate) fn window_key(&self) -> u64 {
        let next = self.next_key();
        if next <= self.window_end {
            next
        } else {
            self.scheduled_key
        }
    }

    pub(crate) fn hide_beyond_window(&mut self) {
        self.requested_keys
            .retain(|&frame| frame <= self.window_end);
        self.scene_changes.retain(|change| {
            change.flash.start <= self.window_end
                && change.shown_by <= self.window_end.max(change.flash.start)
        });
        self.repeats.retain(|&frame| frame <= self.window_end);
    }

    /// Whether the next [`Self::plan`] starts a scene, as far as the frames of
    /// [`Self::set_window`] show it.
    pub(crate) fn window_ends_at_scene(&self) -> bool {
        let next = self.next_display;
        next == self.scheduled_key || next <= self.window_end && self.starts_scene()
    }

    /// The number of frames from the next one to the key frame after it.
    pub(crate) fn key_distance(&self) -> usize {
        let next = self.next_display;
        let key = Some(self.next_key()).filter(|&key| key > next);
        let key = key.or_else(|| self.key_after(next));
        let frames = key.map_or(self.keyint, |key| (key - next).min(self.keyint));
        usize::try_from(frames).unwrap_or(usize::MAX)
    }

    /// The number of frames the next [`Self::plan`] takes from `queued` input
    /// frames: [`Self::next_span`], but a mini-GOP that a scene or the end of
    /// the input cuts short takes the largest power of two, so that each of
    /// its frames has its references at equal distances. A mini-GOP with
    /// repeats or up to an open-loop key frame stays whole.
    pub(crate) fn next_len(&self, queued: usize, ended: bool) -> Option<usize> {
        let span = self.next_span(queued, ended)?;
        let whole =
            span as u64 >= self.longest_plan() || self.sef_repeat || self.reaches_open_loop_key();
        Some(self.len_off_flash(if whole { span } else { 1 << span.ilog2() }))
    }

    /// The same length without the split, for a window that cannot tell its
    /// own end from the end of the input: the first frame of a scene alone, a
    /// leading repeat alone, else a mini-GOP of up to `mini_gop_size` coded
    /// frames that stops before the next scene and within half the order-hint
    /// window of the last shown reference. `None` while too few frames are
    /// queued, unless the input has `ended`.
    pub(crate) fn next_span(&self, queued: usize, ended: bool) -> Option<usize> {
        if queued == 0 {
            return None;
        }
        if self.starts_scene() || self.switch_barrier_next() {
            return Some(1);
        }
        let next = self.next_display;
        let to_end = self.next_scene(next + 1) - next + u64::from(self.reaches_open_loop_key());
        if self.sef_repeat {
            return self.next_len_with_repeats(queued, ended, to_end);
        }
        let wanted = usize::try_from(to_end.min(self.longest_plan())).unwrap_or(usize::MAX);
        (queued >= wanted || ended).then_some(queued.min(wanted))
    }

    /// Plans the next `len` input frames, as [`Self::next_len`] returned.
    /// Display index 0 is a key frame, so a mini-GOP always follows a coded frame.
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] when a frame finds no slot to refresh:
    /// every slot holds a hidden frame that is not shown yet.
    pub(crate) fn plan(&mut self, len: usize) -> Result<Vec<GopStep>> {
        let mut steps = Vec::new();
        if len == 0 {
            return Ok(steps);
        }
        let first = self.next_display;
        let last = first + len as u64 - 1;
        let mut anchor = first.saturating_sub(1);
        let key_at = self.next_key();
        if self.sef_repeat {
            self.repeats.retain(|&repeat| repeat >= first);
            let oh_repeat_limit = self.repeat_order_hint_limit();
            if first < oh_repeat_limit
                && self.is_marked_repeat(first, key_at)
                && !self.switch_barrier_next()
            {
                return self.plan_leading_repeat(first);
            }
        }
        let starts_scene = self.starts_scene();
        if starts_scene {
            self.scene.start = first;
        }
        if first == key_at {
            self.flush_pending_sef(&mut steps);
            if first == self.scheduled_key && self.scheduled_key > self.start_display {
                self.periodic_keys += 1;
            }
            self.scheduled_key = first + self.keyint;
            let hidden = self.repack_hidden();
            let base = self.code(first, FrameType::Key, !hidden, 0, hidden)?;
            steps.push(GopStep::Code(base));
            if hidden {
                self.defer_hidden(0, first);
            } else if self.embedded_layers > 1 {
                steps.push(self.code_embedded_layer1(&base)?);
            }
            anchor = first;
        } else if self.switch_barrier_next() {
            self.plan_switch_barrier(first, anchor, &mut steps)?;
            anchor = first;
        } else if last == self.scheduled_key && self.open_loop_next() {
            self.periodic_keys += 1;
            self.scheduled_key = last + self.keyint;
            self.open_loop_display = Some(last);
        }
        if last > anchor {
            self.mini_gops += 1;
            self.switch_next = self.open_loop_display.is_none()
                && self.switch_frames > 0
                && self.mini_gops.is_multiple_of(self.switch_frames);
            self.intra_only_next = self.open_loop_display.is_none()
                && !self.switch_next
                && (starts_scene
                    || self.intra_only > 0 && self.mini_gops.is_multiple_of(self.intra_only));
            if self.switch_next && self.switch_kind == SwitchKind::Restricted {
                self.restrict(anchor);
            }
            let start = anchor + 1;
            let coded = if self.sef_repeat && self.repeats.iter().any(|&r| r > start && r <= last) {
                (start..=last)
                    .filter(|&d| d == start || !self.is_marked_repeat(d, key_at))
                    .collect()
            } else {
                Vec::new()
            };
            let reference_layers = if self.olk_output(start) {
                let reserved = 2 + usize::from(!coded.is_empty());
                self.ref_slots.saturating_sub(reserved) as u8
            } else if !coded.is_empty()
                || self.adapt_ref_layers && self.reference_layers > 0 && last - anchor > 8
            {
                u8::MAX
            } else {
                self.reference_layers
            };
            let order = DisplayOrder {
                first: start,
                last,
                coded,
                reference_layers,
            };
            let start_layer = if self.low_delay_hierarchy()
                && order.len() == 1
                && !self.switch_next
                && !self.intra_only_next
                && self.open_loop_display != Some(last)
            {
                self.low_delay_layer(last)
            } else {
                0
            };
            self.place(&order, 0, order.len(), start_layer, &mut steps)?;
        }
        if let Some(open_loop) = self.open_loop_display.take() {
            let output = (!self.implicit_output).then_some(first);
            for held in &mut self.slots {
                if held.is_some_and(|held| {
                    held.display_index != open_loop && Some(held.display_index) != output
                }) {
                    *held = None;
                }
            }
        }
        self.next_display = last + 1;
        self.requested_keys.retain(|&frame| frame > last);
        self.scene_changes.retain(|change| change.flash.end > last);
        let end = self.next_scene(last + 1);
        for step in &mut steps {
            if let GopStep::Code(frame) = step {
                frame.scene.end = end;
            }
        }
        Ok(steps)
    }

    /// Whether low-delay (`mini_gop_size == 1`) uses a cyclic 4-frame temporal
    /// hierarchy (`L0` anchor every 4 frames, `L1` mid-cycle, `L2` leaf).
    pub(crate) fn low_delay_hierarchy(&self) -> bool {
        self.low_delay_hierarchy
            && self.mini_gop_size == 1
            && !self.bru
            && self.ref_slots >= 3
            && self.reference_layers >= 2
            && self.embedded_layers == 1
            && self.max_tlayer_id == 0
    }

    /// Cyclic layer (`0`, `1`, or `2`) of a low-delay inter frame at `display`.
    fn low_delay_layer(&self, display: u64) -> u8 {
        match (display - self.scene.start) % 4 {
            0 => 0,
            2 => 1,
            _ => 2,
        }
    }

    /// Codes the last picture in `lo..hi` first. Only the coded pictures split
    /// the pyramid. Each output carries its repeats before the next output.
    fn place(
        &mut self,
        order: &DisplayOrder,
        lo: usize,
        hi: usize,
        layer: u8,
        steps: &mut Vec<GopStep>,
    ) -> Result<()> {
        let display = order.display(hi - 1);
        let repeats = display + 1..order.display(hi);
        let hidden = hi - lo > 1 || layer == 0 && self.repack_hidden();
        let kind = if self.open_loop_display == Some(display) {
            FrameType::Key
        } else {
            FrameType::Inter
        };
        let low_delay_keep = self.low_delay_hierarchy() && (layer < 2 || self.ref_slots >= 4);
        let keep = hidden
            || low_delay_keep
            || !repeats.is_empty()
            || hi + 1 == order.len()
                && !self.olk_output(order.first)
                && (!order.coded.is_empty() || self.advance_shown(order.last));
        if !hidden {
            self.flush_pending_sef(steps);
        }
        let output = self.olk_output(display);
        let mut frame = self.code(display, kind, !hidden, layer, keep || output)?;
        if output {
            let slot = self.hidden_slot(order.last)?;
            frame.leading = false;
            frame.ref_slots = 1 << slot;
            frame.primary_slot = Some(slot);
        }
        steps.push(GopStep::Code(frame));
        if hidden {
            let mut lo = lo;
            if frame.open_loop && !self.implicit_output {
                self.place(order, lo, lo + 1, layer + 1, steps)?;
                lo += 1;
            }
            self.fill(order, lo, hi, layer + 1, steps)?;
            self.flush_pending_sef(steps);
            let slot = self.hidden_slot(display)?;
            if self.repack_hidden() && repeats.is_empty() {
                self.defer_hidden(slot, display);
            } else {
                self.show_hidden(slot, display, hi - lo == 1 || self.after_output, steps);
            }
        } else if self.embedded_layers > 1 {
            steps.push(self.code_embedded_layer1(&frame)?);
        }
        if !repeats.is_empty() {
            let slot = frame.first_refresh_slot().ok_or(Error::Unsupported {
                what: "a repeat of a frame without a reference slot",
            })?;
            self.emit_repeats(slot, repeats, steps);
        }
        Ok(())
    }

    /// Whether the last shown frame of the mini-GOP refreshes a slot. Under a
    /// [`Self::with_reference_layers`] limit it does so only when the next
    /// mini-GOP could leave half the order-hint window of the newest shown
    /// frame, whose slot no hidden frame takes (§ 5.18.2).
    fn advance_shown(&self, last: u64) -> bool {
        let next_last = last + self.mini_gop_size;
        self.reference_layers == u8::MAX
            || next_last >= self.max_disp_display() + self.half_order_hint_window()
    }

    fn hidden_slot(&self, display: u64) -> Result<u32> {
        self.slots
            .iter()
            .position(|held| {
                held.is_some_and(|held| held.display_index == display && held.awaiting_show)
            })
            .map(|slot| slot as u32)
            .ok_or(Error::Unsupported {
                what: "a show-existing frame of an evicted frame",
            })
    }

    fn defer_hidden(&mut self, slot: u32, display_index: u64) {
        self.pending_sef = Some(PendingSef {
            slot,
            display_index,
            order_hint: None,
            leading: self.leading(display_index),
        });
    }

    fn show_hidden(
        &mut self,
        slot: u32,
        display_index: u64,
        opens_temporal_unit: bool,
        steps: &mut Vec<GopStep>,
    ) {
        if let Some(held) = self.slots[slot as usize].as_mut() {
            held.awaiting_show = false;
        }
        if !self.implicit_output {
            steps.push(GopStep::ShowExisting {
                slot,
                display_index,
                order_hint: None,
                leading: self.leading(display_index),
                opens_temporal_unit,
            });
        }
        self.after_output = true;
    }

    fn fill(
        &mut self,
        order: &DisplayOrder,
        lo: usize,
        hi: usize,
        layer: u8,
        steps: &mut Vec<GopStep>,
    ) -> Result<()> {
        if layer > order.reference_layers {
            for index in lo + 1..hi {
                self.place(order, index - 1, index, layer, steps)?;
            }
        } else if hi - lo > 1 {
            let mid = if lo == 1 && hi == order.len() && self.olk_output(order.first) {
                lo + (hi - lo).div_ceil(2)
            } else {
                lo + (hi - lo) / 2
            };
            self.place(order, lo, mid, layer, steps)?;
            self.fill(order, mid, hi, layer + 1, steps)?;
        }
        Ok(())
    }

    fn code(
        &mut self,
        display_index: u64,
        frame_type: FrameType,
        show_frame: bool,
        layer: u8,
        keep_slot: bool,
    ) -> Result<GopFrame> {
        let open_loop = self.open_loop_display == Some(display_index);
        let switch = (frame_type == FrameType::Inter && layer == 0)
            .then(|| core::mem::take(&mut self.switch_next))
            .filter(|&next| next)
            .map(|_| self.switch_kind);
        if switch == Some(SwitchKind::Ras) {
            return self.code_ras(display_index, show_frame);
        }
        let tlayer = self.tlayer(layer);
        let pool_end = if self.embedded_layers > 1 {
            self.ref_slots / 2
        } else {
            self.ref_slots
        };
        let (slot, refresh_frame_flags) = if open_loop {
            let slot = self.refresh_slot_in(0..pool_end, false, tlayer)?;
            (Some(slot), 1 << slot)
        } else if frame_type == FrameType::Key {
            self.slots = [None; MAX_REF_SLOTS];
            self.key_display = display_index;
            self.hint_base = display_index;
            let flags = if self.embedded_layers > 1 {
                1
            } else {
                (1 << self.ref_slots) - 1
            };
            (Some(0), flags)
        } else if show_frame && layer > 0 && !keep_slot {
            (None, 0)
        } else if self.bru {
            (Some(0), 1)
        } else if self.low_delay_hierarchy() && show_frame {
            let slot = self.low_delay_slot_in(0..pool_end, layer)?;
            (Some(slot), 1 << slot)
        } else {
            let slot = self.refresh_slot_in(0..pool_end, show_frame, tlayer)?;
            (Some(slot), 1 << slot)
        };
        let held_slots = self.held_slots(0..pool_end, |_| true);
        let (mut ref_slots, hint_slots) = if self.free_siblings {
            self.free_sibling_slots(layer, held_slots)
        } else {
            (held_slots, 0)
        };
        if display_index != self.scene.start {
            ref_slots &= self.held_slots(0..pool_end, |held| self.in_scene(held));
        }
        let primary_slot = (0..pool_end)
            .filter(|slot| ref_slots >> slot & 1 == 1)
            .filter_map(|slot| {
                self.slots[slot]
                    .filter(|held| held.layer <= layer && !held.restricted)
                    .map(|held| {
                        let distance = held.display_index.abs_diff(display_index);
                        let key = held.display_index == self.key_display;
                        ((layer - held.layer, key, distance), slot as u32)
                    })
            })
            .min()
            .map(|(_, slot)| slot);
        let intra_only = frame_type == FrameType::Inter
            && layer == 0
            && core::mem::take(&mut self.intra_only_next);
        let primary_slot = primary_slot.filter(|_| !intra_only && !open_loop && switch.is_none());
        if let Some(slot) = slot {
            self.slots[slot] = Some(Slot {
                display_index,
                layer,
                awaiting_show: !show_frame,
                shown: show_frame,
                restricted: false,
            });
        }
        let closes_temporal_unit =
            self.embedded_layers <= 1 && (show_frame || self.implicit_output);
        let frame = GopFrame {
            frame_index: self.next_frame,
            display_index,
            frame_type,
            order_hint: (display_index - self.hint_base) as u32,
            show_frame,
            layer,
            tlayer: TemporalLayerId::from_bits(tlayer),
            mlayer: EmbeddedLayerId::BASE,
            refresh_frame_flags,
            ref_slots,
            explicit_map: ref_slots != held_slots,
            primary_slot,
            opens_temporal_unit: self.after_output,
            closes_temporal_unit,
            intra_only,
            implicit_output: self.implicit_output && !show_frame,
            open_loop,
            leading: self.leading(display_index),
            switch,
            scene: self.scene,
            hint_slots,
        };
        self.next_frame += 1;
        self.after_output = closes_temporal_unit;
        Ok(frame)
    }

    fn held_slots(&self, pool: core::ops::Range<usize>, keep: impl Fn(&Slot) -> bool) -> u32 {
        pool.filter(|&slot| self.slots[slot].as_ref().is_some_and(&keep))
            .fold(0, |mask, slot| mask | 1 << slot)
    }

    fn in_scene(&self, held: &Slot) -> bool {
        held.display_index >= self.scene.start
    }

    /// The slots that a frame of `layer` references under
    /// [`Self::with_free_siblings`], and its [`GopFrame::hint_slots`]. A leaf that
    /// is stored for the order hints is above all later frames. A base frame does
    /// not reference it, nor does a frame that codes its map once the leaf is
    /// older than the longest mini-GOP.
    fn free_sibling_slots(&self, layer: u8, held_slots: u32) -> (u32, u32) {
        let slots = self.held_slots(0..self.ref_slots, |held| {
            let earlier = held.display_index < self.next_display;
            held.shown || held.layer < layer.max(1) || layer > 0 && earlier
        });
        if layer > 0 && slots == held_slots {
            return (slots, 0);
        }
        let leaves = self.held_slots(0..self.ref_slots, |held| {
            let old = held.display_index + self.mini_gop_size < self.next_display;
            held.shown && held.layer > 0 && (layer == 0 || old)
        });
        (slots & !leaves, leaves)
    }

    /// Codes the embedded quality refinement layer (`obu_mlayer_id = 1`) for
    /// the temporal unit opened by `base` (`obu_mlayer_id = 0`), refreshing a
    /// slot in the upper disjoint half of the reference buffer.
    #[cold]
    #[inline(never)]
    fn code_embedded_layer1(&mut self, base: &GopFrame) -> Result<GopStep> {
        let ml0_slots = self.ref_slots / 2;
        let slot = self.refresh_slot_in(ml0_slots..self.ref_slots, true, 0)?;
        let held_slots = self.held_slots(0..self.ref_slots, |_| true);
        let ref_slots = self.held_slots(0..self.ref_slots, |held| self.in_scene(held));
        let primary_slot = (ml0_slots..self.ref_slots)
            .filter_map(|index| {
                self.slots[index]
                    .filter(|held| self.in_scene(held))
                    .map(|held| {
                        (
                            held.display_index.abs_diff(base.display_index),
                            index as u32,
                        )
                    })
            })
            .min()
            .map(|(_, index)| index)
            .or_else(|| base.first_refresh_slot());
        self.slots[slot] = Some(Slot {
            display_index: base.display_index,
            layer: 0,
            awaiting_show: false,
            shown: true,
            restricted: false,
        });
        let frame = GopFrame {
            frame_index: self.next_frame,
            display_index: base.display_index,
            frame_type: FrameType::Inter,
            order_hint: base.order_hint,
            show_frame: true,
            layer: 0,
            tlayer: TemporalLayerId::BASE,
            mlayer: EmbeddedLayerId::from_bits(1),
            refresh_frame_flags: 1 << slot,
            ref_slots,
            explicit_map: ref_slots != held_slots,
            primary_slot,
            opens_temporal_unit: false,
            closes_temporal_unit: true,
            intra_only: false,
            implicit_output: false,
            open_loop: false,
            leading: false,
            switch: None,
            scene: self.scene,
            hint_slots: 0,
        };
        self.next_frame += 1;
        self.after_output = true;
        Ok(GopStep::Code(frame))
    }

    /// Codes `display_index` as a RAS frame (§ 7.4.5) that references the
    /// key frame alone: it refreshes every other slot, and only the first one
    /// it refreshes stays valid (§ 7.23).
    #[cold]
    #[inline(never)]
    fn code_ras(&mut self, display_index: u64, show_frame: bool) -> Result<GopFrame> {
        let key_slot = self.key_slot().ok_or(Error::Unsupported {
            what: "a RAS frame without its key frame",
        })?;
        let own = (0..self.ref_slots)
            .find(|&slot| slot != key_slot)
            .ok_or(Error::Unsupported {
                what: "a RAS frame without a slot of its own",
            })?;
        let all = (1u32 << self.ref_slots) - 1;
        for (slot, held) in self.slots.iter_mut().enumerate() {
            if slot != key_slot {
                *held = None;
            }
        }
        self.slots[own] = Some(Slot {
            display_index,
            layer: 0,
            awaiting_show: !show_frame,
            shown: show_frame,
            restricted: false,
        });
        let frame = GopFrame {
            frame_index: self.next_frame,
            display_index,
            frame_type: FrameType::Inter,
            order_hint: (display_index - self.hint_base) as u32,
            show_frame,
            layer: 0,
            refresh_frame_flags: all & !(1 << key_slot),
            ref_slots: 1 << key_slot,
            explicit_map: false,
            primary_slot: None,
            opens_temporal_unit: self.after_output,
            closes_temporal_unit: show_frame || self.implicit_output,
            intra_only: false,
            implicit_output: self.implicit_output && !show_frame,
            open_loop: false,
            leading: false,
            switch: Some(SwitchKind::Ras),
            scene: self.scene,
            hint_slots: 0,
            tlayer: TemporalLayerId::BASE,
            mlayer: EmbeddedLayerId::BASE,
        };
        self.next_frame += 1;
        self.after_output = show_frame || self.implicit_output;
        Ok(frame)
    }

    /// Makes every held slot a restricted reference before the restricted
    /// switch frame of the mini-GOP after the coded frame `anchor`, whose
    /// `OrderHint` restarts at `anchor` (§ 5.18.2 `get_disp_order_hint`).
    /// The previous mini-GOPs are shown, so the switch frame outputs no
    /// waiting frame early (`is_frame_eligible_for_output`).
    #[cold]
    #[inline(never)]
    fn restrict(&mut self, anchor: u64) {
        for held in self.slots.iter_mut().flatten() {
            held.restricted = true;
        }
        self.hint_base = anchor;
    }

    /// The slot of the last key frame, while it holds it.
    fn key_slot(&self) -> Option<usize> {
        (0..self.ref_slots).find(|&slot| {
            self.slots[slot].is_some_and(|held| held.display_index == self.key_display)
        })
    }

    /// An explicit OLK unit outputs its first display as a regular frame.
    /// Leading frames cannot overwrite either refreshed slot (§ 6.17.2).
    /// A leading picture with repeats needs a third slot.
    fn olk_output(&self, display: u64) -> bool {
        !self.implicit_output && self.open_loop_display.is_some() && display == self.next_display
    }

    /// Whether `display_index` precedes the open-loop key frame being planned.
    fn leading(&self, display_index: u64) -> bool {
        self.open_loop_display
            .is_some_and(|key| display_index < key)
    }

    /// An empty slot, else the lowest-priority unawaited slot of `tlayer` or
    /// above; `newest_shown` is taken last by shown frames only (§ 5.18.2).
    /// Without `free_siblings`, stale/out-of-scene slots evict first, then
    /// higher pyramid layers, protecting recent L0 bases (and the key in >=12 slots).
    fn refresh_slot_in(
        &self,
        range: core::ops::Range<usize>,
        show_frame: bool,
        tlayer: u8,
    ) -> Result<usize> {
        if let Some(empty) = range.clone().find(|&slot| self.slots[slot].is_none()) {
            return Ok(empty);
        }
        let newest_shown = self.slots[range.clone()]
            .iter()
            .flatten()
            .filter(|held| held.shown && !held.restricted)
            .map(|held| held.display_index)
            .max();
        let pinned = (self.switch_kind == SwitchKind::Ras && self.switch_frames > 0)
            .then(|| self.key_slot())
            .flatten();
        let wide_dpb = range.len() >= 12;
        let layer_aware = !self.free_siblings && self.max_tlayer_id == 0;
        let max_bases = if layer_aware && wide_dpb { 4 } else { 2 };
        let keeps_bases = self.free_siblings && self.key_slot().is_none();
        let newer_bases = |base: &Slot| {
            let newer = |held: &Slot| {
                held.layer == 0
                    && !held.restricted
                    && self.in_scene(held)
                    && held.display_index > base.display_index
            };
            self.held_slots(range.clone(), newer).count_ones()
        };
        range
            .clone()
            .filter(|&slot| Some(slot) != pinned)
            .filter_map(|slot| {
                self.slots[slot]
                    .filter(|held| {
                        !held.awaiting_show
                            && self.tlayer(held.layer) >= tlayer
                            && !self.olk_output(held.display_index)
                    })
                    .map(|held| {
                        let newest = Some(held.display_index) == newest_shown;
                        let (tier, layer_key) = if newest {
                            (4u8, 0u8)
                        } else if !layer_aware {
                            let keep = keeps_bases && held.layer == 0 && newer_bases(&held) < 2;
                            (u8::from(keep), 0)
                        } else if !self.in_scene(&held) || held.restricted {
                            (0, 0)
                        } else if held.layer == 0 {
                            let newer = newer_bases(&held);
                            let keep_key = wide_dpb && held.display_index == self.key_display;
                            if keep_key || newer == 0 || (wide_dpb && newer < max_bases) {
                                (3, 0)
                            } else if newer < max_bases {
                                (1, u8::MAX)
                            } else {
                                (0, 0)
                            }
                        } else if held.display_index >= self.next_display {
                            (2, 0)
                        } else {
                            (1, u8::MAX - held.layer)
                        };
                        (newest, tier, layer_key, held.display_index, slot)
                    })
            })
            .filter(|&(newest, ..)| show_frame || !newest)
            .min()
            .map(|(.., slot)| slot)
            .ok_or(Error::Unsupported {
                what: "more hidden frames than reference slots",
            })
    }

    /// Slot selection for low-delay hierarchy: `L1` and `L2` each reuse their
    /// dedicated rolling slot (or take an empty slot) so periodic `L0` anchors
    /// persist across multiple 4-frame cycles; `L0` takes an empty slot or
    /// evicts the oldest unpinned `L0` slot.
    fn low_delay_slot_in(&self, range: core::ops::Range<usize>, layer: u8) -> Result<usize> {
        let pinned = (self.switch_kind == SwitchKind::Ras && self.switch_frames > 0)
            .then(|| self.key_slot())
            .flatten();
        if layer > 0
            && let Some(slot) = range.clone().find(|&slot| {
                Some(slot) != pinned
                    && self.slots[slot]
                        .is_some_and(|held| !held.awaiting_show && held.layer == layer)
            })
        {
            return Ok(slot);
        }
        if let Some(empty) = range.clone().find(|&slot| self.slots[slot].is_none()) {
            return Ok(empty);
        }
        if layer == 0
            && let Some((_, slot)) = range
                .clone()
                .filter(|&slot| Some(slot) != pinned)
                .filter_map(|slot| {
                    self.slots[slot]
                        .filter(|held| !held.awaiting_show && held.layer == 0)
                        .map(|held| (held.display_index, slot))
                })
                .min()
        {
            return Ok(slot);
        }
        self.refresh_slot_in(range, true, 0)
    }
}

/// The next wave of `steps`. It ends after the next frame that refreshes a slot,
/// or with `overlap` after the last base frame: the base frame of the next
/// mini-GOP waits for that one alone, so the frames between the two code beside
/// it. A show-existing frame does not end a wave: it changes only the output
/// flag of its slot and the frame counter of the § 7.20 buffer, and coding a
/// frame reads neither.
pub(crate) fn next_wave(steps: &[GopStep], overlap: bool) -> &[GopStep] {
    let end = if overlap {
        steps.iter().rposition(GopStep::is_base)
    } else {
        steps.iter().position(GopStep::refreshes)
    };
    end.map_or(steps, |end| &steps[..=end])
}

/// The positions in `earlier`, the frames that code before `frame`, of the last
/// ones to refresh each slot that `frame` references or takes its order hint
/// from, in coding order.
pub(crate) fn frames_before<'a>(
    earlier: impl DoubleEndedIterator<Item = &'a GopFrame> + ExactSizeIterator,
    frame: &GopFrame,
) -> Vec<usize> {
    let mut slots =
        frame.ref_slots | frame.hint_slots | frame.primary_slot.map_or(0, |slot| 1u32 << slot);
    let mut before = Vec::new();
    for (index, other) in earlier.enumerate().rev() {
        if other.refresh_frame_flags & slots != 0 {
            slots &= !other.refresh_frame_flags;
            before.push(index);
        }
    }
    before.reverse();
    before
}

/// Frame `frame_index` of a flat IPPP stream with key frames every `keyint` frames.
#[cfg(test)]
pub(crate) fn plan(frame_index: u64, keyint: NonZeroU32) -> GopFrame {
    let mut planner = GopPlanner::new(keyint, 1).with_low_delay_hierarchy(false);
    let mut frame = None;
    for _ in 0..=frame_index {
        if let Ok([GopStep::Code(coded)]) = planner.plan(1).as_deref() {
            frame = Some(*coded);
        }
    }
    frame.unwrap_or_else(|| unreachable!("IPPP codes every input frame"))
}

mod header;
mod repack;
pub(crate) use header::{
    FrameTools, REFINE_ALL, REFINE_NONE, REFINE_SWITCHABLE, TipFrameChoice, best_cdf_update_tile,
    coded_grain_seed, frame_tiles, frame_tools, resolve_primary_ref, show_existing_unit,
    shown_grain_seed,
};
use repack::PendingSef;

#[cfg(test)]
#[path = "gop_tests.rs"]
pub(crate) mod tests;
