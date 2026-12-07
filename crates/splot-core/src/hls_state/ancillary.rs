// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared ancillary HLS state: metadata persistence, content interpretation, quantizer matrices, and MFH slots.

use crate::annexb::ObuEnvelope;
use crate::headers::content_interpretation::ContentInterpretation;
use crate::headers::frame::SetupQmParams;
use crate::headers::metadata::{MetadataType, MetadataUnit};
use crate::headers::quantizer_matrix::{NUM_CUSTOM_QMS, QuantizerMatrixLevel, QuantizerMatrixObu};
use crate::headers::sequence::{MLayerPresenceMap, SequenceHeader, SequenceHeaderId};
use crate::hls::{MAX_MFH_NUM, MfhId, MultiFrameHeader, MultiFrameHeaderRecord};
use crate::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

/// `muh_layer_idc == 1`: applies to all embedded layers in scope (§ 6.16.3).
pub const METADATA_LAYER_GLOBAL: u8 = 1;
/// `muh_layer_idc == 2`: applies to the carrying OBU's embedded layer (§ 6.16.3).
pub const METADATA_LAYER_CURRENT: u8 = 2;
/// `muh_layer_idc == 3`: applies to explicit layer bitmaps (§ 6.16.3).
pub const METADATA_LAYER_VALUES: u8 = 3;

/// Persistence scope of a metadata unit (`muh_persistence_idc`; AV2 § 6.16.3).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetadataPersistence {
    /// Persists across CVS boundaries and ignores cancellation.
    Global,
    /// Persists within the CVS until cancelled or replaced in the same scope.
    Basic,
    /// Applies only to the next picture(s) in scope and expires once attached.
    No,
    /// Enhanced persistence within the CVS until cancelled or replaced in the same scope.
    Enhanced,
    /// Reserved persistence indicator.
    Reserved,
}

impl MetadataPersistence {
    /// Decodes a raw `muh_persistence_idc` value.
    #[must_use]
    pub const fn from_idc(idc: u8) -> Self {
        match idc {
            0 => Self::Global,
            1 => Self::Basic,
            2 => Self::No,
            3 => Self::Enhanced,
            _ => Self::Reserved,
        }
    }
}

/// Parsed metadata store or cancel action produced by an `OBU_METADATA_SHORT` or `OBU_METADATA_GROUP`.
#[derive(Clone, Debug)]
pub enum MetadataAction {
    /// Cancels non-global persisted metadata of `MetadataType`.
    Cancel(MetadataType),
    /// Stores one metadata unit with its raw header targeting.
    Store {
        /// `muh_layer_idc`.
        layer_idc: u8,
        /// Raw `muh_persistence_idc`.
        persistence_idc: u8,
        /// Carrying OBU's embedded layer id.
        source_mlayer: EmbeddedLayerId,
        /// Optional global `muh_xlayer_map`.
        xlayer_map: Option<u32>,
        /// Per-xlayer `muh_mlayer_map` bytes.
        mlayer_maps: Vec<u8>,
        /// Parsed metadata payload unit.
        unit: MetadataUnit,
    },
}

/// One retained metadata item inside [`MetadataScopeStore`].
#[derive(Clone, Debug)]
pub struct ActiveMetadata {
    /// Parsed metadata payload unit.
    pub unit: MetadataUnit,
    /// Decoded persistence class.
    pub persistence: MetadataPersistence,
    /// Raw `muh_persistence_idc` (preserved when replaying global items into new layers).
    pub persistence_idc: u8,
    /// `muh_layer_idc`.
    pub layer_idc: u8,
    /// Carrying OBU's embedded layer id.
    pub source_mlayer: EmbeddedLayerId,
    /// Optional global `muh_xlayer_map` (populated in global-scope stores).
    pub xlayer_map: Option<u32>,
    /// Retained `muh_mlayer_map` bytes (global store) or single-layer map (layer store).
    pub mlayer_maps: Vec<u8>,
    /// Temporal unit index at which this item was stored.
    pub tu_index: u64,
}

impl ActiveMetadata {
    fn same_scope(&self, other: &Self) -> bool {
        self.layer_idc == other.layer_idc
            && self.source_mlayer == other.source_mlayer
            && self.xlayer_map == other.xlayer_map
            && self.mlayer_maps == other.mlayer_maps
    }

    /// Returns `true` when this item applies to `mlayer` in a per-xlayer store.
    #[must_use]
    pub fn applies_to_layer(&self, mlayer: EmbeddedLayerId) -> bool {
        match self.layer_idc {
            0 | METADATA_LAYER_GLOBAL => true,
            METADATA_LAYER_CURRENT => self.source_mlayer == mlayer,
            METADATA_LAYER_VALUES => self
                .mlayer_maps
                .first()
                .is_some_and(|&map| map & (1u8 << mlayer.get()) != 0),
            _ => false,
        }
    }

    /// Converts this retained item back into a [`MetadataAction::Store`].
    #[must_use]
    pub fn to_action(&self) -> MetadataAction {
        MetadataAction::Store {
            layer_idc: self.layer_idc,
            persistence_idc: self.persistence_idc,
            source_mlayer: self.source_mlayer,
            xlayer_map: self.xlayer_map,
            mlayer_maps: self.mlayer_maps.clone(),
            unit: self.unit.clone(),
        }
    }
}

/// Shared metadata persistence store for either global scope or one concrete extended layer.
#[derive(Clone, Debug, Default)]
pub struct MetadataScopeStore {
    items: Vec<ActiveMetadata>,
}

impl MetadataScopeStore {
    /// Borrows all currently retained metadata items.
    #[must_use]
    pub fn items(&self) -> &[ActiveMetadata] {
        &self.items
    }

    /// Returns `true` when no items are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Number of currently retained metadata items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Drops `No`-persistence items at the start of a new temporal unit (global scope).
    pub fn expire_no_persistence(&mut self) {
        self.items
            .retain(|item| item.persistence != MetadataPersistence::No);
    }

    /// Drops items stored prior to `tu_index` at a CVS start.
    pub fn prune_before_tu(&mut self, tu_index: u64) {
        self.items.retain(|item| item.tu_index == tu_index);
    }

    /// Cancels all non-global items matching `metadata_type`.
    pub fn cancel(&mut self, metadata_type: MetadataType) {
        self.items.retain(|item| {
            item.unit.metadata_type != metadata_type
                || item.persistence == MetadataPersistence::Global
        });
    }

    /// Applies a global-scope [`MetadataAction`] at `tu_index` without projecting to a concrete xlayer.
    pub fn apply_global(&mut self, action: &MetadataAction, tu_index: u64) {
        match action {
            MetadataAction::Cancel(metadata_type) => self.cancel(*metadata_type),
            MetadataAction::Store {
                layer_idc,
                persistence_idc,
                source_mlayer,
                xlayer_map,
                mlayer_maps,
                unit,
            } => self.insert(ActiveMetadata {
                unit: unit.clone(),
                persistence: MetadataPersistence::from_idc(*persistence_idc),
                persistence_idc: *persistence_idc,
                layer_idc: *layer_idc,
                source_mlayer: *source_mlayer,
                xlayer_map: *xlayer_map,
                mlayer_maps: mlayer_maps.clone(),
                tu_index,
            }),
        }
    }

    /// Applies `action` coming from `source_xlayer` into a per-xlayer store for `active_xlayer`.
    pub fn apply_for_xlayer(
        &mut self,
        active_xlayer: ExtendedLayerId,
        source_xlayer: ExtendedLayerId,
        action: MetadataAction,
        tu_index: u64,
    ) {
        match action {
            MetadataAction::Cancel(metadata_type) => {
                if source_xlayer.is_global() || source_xlayer == active_xlayer {
                    self.cancel(metadata_type);
                }
            }
            MetadataAction::Store {
                layer_idc,
                persistence_idc,
                source_mlayer,
                xlayer_map,
                mlayer_maps,
                unit,
            } => {
                let projected_map = if source_xlayer.is_global() {
                    if let Some(map) = xlayer_map {
                        let mask = 1u32 << u32::from(active_xlayer.get());
                        if map & mask == 0 {
                            return;
                        }
                        let slot = (map & (mask - 1)).count_ones() as usize;
                        mlayer_maps.get(slot).copied()
                    } else {
                        mlayer_maps.first().copied()
                    }
                } else {
                    mlayer_maps.first().copied()
                };
                self.insert_layer_entry(
                    layer_idc,
                    persistence_idc,
                    source_mlayer,
                    projected_map,
                    unit,
                    tu_index,
                );
            }
        }
    }

    /// Inserts an already-projected per-xlayer metadata entry.
    pub fn insert_layer_entry(
        &mut self,
        layer_idc: u8,
        persistence_idc: u8,
        source_mlayer: EmbeddedLayerId,
        mlayer_map: Option<u8>,
        unit: MetadataUnit,
        tu_index: u64,
    ) {
        self.insert(ActiveMetadata {
            unit,
            persistence: MetadataPersistence::from_idc(persistence_idc),
            persistence_idc,
            layer_idc,
            source_mlayer,
            xlayer_map: None,
            mlayer_maps: mlayer_map.into_iter().collect(),
            tu_index,
        });
    }

    fn insert(&mut self, candidate: ActiveMetadata) {
        match candidate.persistence {
            MetadataPersistence::Global => self.items.retain(|existing| {
                existing.unit.metadata_type != candidate.unit.metadata_type
                    || existing.persistence != MetadataPersistence::Global
            }),
            MetadataPersistence::Basic | MetadataPersistence::Enhanced => {
                self.items.retain(|existing| {
                    existing.unit.metadata_type != candidate.unit.metadata_type
                        || existing.persistence == MetadataPersistence::Global
                        || !existing.same_scope(&candidate)
                });
            }
            MetadataPersistence::No | MetadataPersistence::Reserved => {}
        }
        self.items.push(candidate);
    }

    /// Collects all metadata units applicable to `mlayer` and expires applied `No`-persistence units.
    pub fn snapshot_and_expire(&mut self, mlayer: EmbeddedLayerId) -> Vec<MetadataUnit> {
        let out = self
            .items
            .iter()
            .filter(|unit| unit.applies_to_layer(mlayer))
            .map(|unit| unit.unit.clone())
            .collect();
        self.items.retain(|unit| {
            unit.persistence != MetadataPersistence::No || !unit.applies_to_layer(mlayer)
        });
        out
    }
}

/// Per-xlayer content-interpretation state with § 6.14 CVS constancy and § 7.3.8.11 inheritance.
#[derive(Clone, Debug, Default)]
pub struct ContentInterpretationState {
    /// Active CI per embedded layer (`0..8`).
    pub active: [Option<ContentInterpretation>; 8],
    /// CI OBUs observed in the current temporal unit per embedded layer.
    pub in_current_tu: [Option<ContentInterpretation>; 8],
    /// Active inheritance presence map and the TU index at which it was established.
    pub inheritance: Option<(MLayerPresenceMap, u64)>,
}

impl ContentInterpretationState {
    /// Resets per-TU CI staging at a temporal delimiter.
    pub fn begin_temporal_unit(&mut self) {
        self.in_current_tu = [None; 8];
    }

    /// Records a parsed CI OBU for `mlayer` in the current TU; returns `false` on same-TU mismatch.
    pub fn observe_in_tu(
        &mut self,
        mlayer: EmbeddedLayerId,
        content: ContentInterpretation,
    ) -> bool {
        let idx = usize::from(mlayer.get());
        if let Some(existing) = self.in_current_tu.get(idx).copied().flatten()
            && existing.information_differs(&content)
        {
            return false;
        }
        if let Some(slot) = self.in_current_tu.get_mut(idx) {
            *slot = Some(content);
        }
        true
    }

    /// Applies CVS-start reset or non-CVS § 6.14 constancy check for a frame in `mlayer`.
    /// Returns `false` when `in_current_tu[mlayer]` conflicts with the active CVS CI.
    pub fn on_frame(
        &mut self,
        mlayer: EmbeddedLayerId,
        starts_cvs: bool,
        sequence: &SequenceHeader,
        tu_index: u64,
    ) -> bool {
        if starts_cvs {
            self.active = self.in_current_tu;
            self.inheritance =
                (sequence.general.max_mlayer_id != EmbeddedLayerId::BASE).then(|| {
                    (
                        sequence.general.mlayer_dependency_map.presence_map(),
                        tu_index,
                    )
                });
            return true;
        }
        let idx = usize::from(mlayer.get());
        if let Some(content) = self.in_current_tu.get(idx).copied().flatten() {
            let existing = if self
                .inheritance
                .as_ref()
                .is_some_and(|(_, tu)| *tu == tu_index)
            {
                self.active.get(idx).copied().flatten()
            } else {
                self.effective(mlayer)
            };
            if existing.is_some_and(|prev| prev.information_differs(&content)) {
                return false;
            }
            if let Some(slot) = self.active.get_mut(idx) {
                *slot = Some(content);
            }
        }
        true
    }

    /// Resolves the effective [`ContentInterpretation`] for `mlayer` including § 7.3.8.11 inheritance.
    #[must_use]
    pub fn effective(&self, mlayer: EmbeddedLayerId) -> Option<ContentInterpretation> {
        let index = usize::from(mlayer.get());
        if let Some(content) = self.active.get(index).copied().flatten() {
            return Some(content);
        }
        let (presence, _) = self.inheritance.as_ref()?;
        let sources =
            presence.content_interpretation_sources(self.active.each_ref().map(Option::is_some));
        let mut layer = mlayer;
        loop {
            let source = sources.get(usize::from(layer.get())).copied().flatten()?;
            if source == layer {
                return self.active[usize::from(layer.get())];
            }
            layer = source;
        }
    }
}

/// One custom quantizer-matrix slot record (`0..NUM_CUSTOM_QMS`), generic over user payload `U`.
#[derive(Clone, Debug)]
pub struct QmSlotRecord<U = ()> {
    /// `QmMLayerId[level]` (`None` for a reset).
    pub mlayer_id: Option<u8>,
    /// `QmTLayerId[level]` (`None` for a reset).
    pub tlayer_id: Option<u8>,
    /// `QmDataPresent[level]`.
    pub data_present: bool,
    /// `QmNumPlanes[level]`.
    pub num_planes: u8,
    /// Optional consumer payload (e.g. decoder `Option<FrameUserQmLevel>` or `()`).
    pub payload: U,
}

/// Violation detected when observing an `OBU_QUANTIZATION_MATRIX` (§ 6.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QmObserveViolation {
    /// A `qm_bit_map == 0` reset OBU appeared after another QM OBU between coded frames.
    DuplicateResetBetweenFrames,
    /// One or more levels in `overlap_mask` were specified twice between coded frames.
    DuplicateLevelBetweenFrames {
        /// Bitmask of duplicate levels.
        overlap_mask: u16,
    },
}

/// Violation detected when checking a frame's `setup_qm_params()` references (§ 6.17.6.2 / § 7.3.8.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameQmViolation {
    /// Referenced custom level is unavailable.
    LevelUnavailable {
        /// Custom QM level (`0..NUM_CUSTOM_QMS`).
        level: usize,
    },
    /// Referenced custom level's `QmNumPlanes` differs from sequence `NumPlanes`.
    PlaneCountMismatch {
        /// Custom QM level.
        level: usize,
        /// Recorded `QmNumPlanes`.
        recorded: u8,
        /// Sequence `NumPlanes`.
        expected: u8,
    },
    /// Referenced custom level violates `MLayerDependencyMap`.
    MlayerDependencyMissing {
        /// Custom QM level.
        level: usize,
        /// Defining QM embedded layer.
        qm_mlayer: u8,
    },
    /// Referenced custom level violates `TLayerDependencyMap`.
    TlayerDependencyMissing {
        /// Custom QM level.
        level: usize,
        /// Defining QM temporal layer.
        qm_tlayer: u8,
    },
}

/// Shared 15-slot quantizer-matrix availability, protection, and poison state machine (§ 6.12 / § 7.3.8.9).
#[derive(Clone, Debug)]
pub struct QmSlotTable<U = ()> {
    /// Per-level availability records (`0..NUM_CUSTOM_QMS`).
    pub slots: [Option<QmSlotRecord<U>>; NUM_CUSTOM_QMS],
    /// `QmProtected[level]` bitmap for the current temporal unit.
    pub qm_protected: u16,
    /// Levels specified by a QM OBU since the last coded frame.
    pub seen_since_frame: u16,
    /// Whether any QM OBU has been observed since the last coded frame.
    pub obu_seen_since_frame: bool,
    /// Levels whose availability is poisoned by an unconfirmed SWITCH/RAS reset.
    pub availability_poisoned: u16,
}

impl<U> Default for QmSlotTable<U> {
    fn default() -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
            qm_protected: 0,
            seen_since_frame: 0,
            obu_seen_since_frame: false,
            availability_poisoned: 0,
        }
    }
}

impl<U> QmSlotTable<U> {
    /// Clears the § 6.12 between-coded-frames duplicate window.
    pub const fn reset_coded_frame_window(&mut self) {
        self.seen_since_frame = 0;
        self.obu_seen_since_frame = false;
    }

    /// Clears `QmProtected` at a temporal delimiter (§ 5.5).
    pub const fn clear_protected(&mut self) {
        self.qm_protected = 0;
    }

    /// Clears unprotected levels at a CLK/OLK key-frame reset (§ 5.18.2).
    pub fn reset_for_key(&mut self) {
        for level in 0..NUM_CUSTOM_QMS {
            if (self.qm_protected >> level) & 1 == 0 {
                self.slots[level] = None;
                self.availability_poisoned &= !(1u16 << level);
            }
        }
    }

    /// Applies a confirmed SWITCH/RAS reset using `presence` (§ 5.18.2).
    pub fn reset_for_switch_or_ras(
        &mut self,
        obu_mlayer_id: EmbeddedLayerId,
        presence: Option<&MLayerPresenceMap>,
    ) {
        for level in 0..NUM_CUSTOM_QMS {
            if (self.qm_protected >> level) & 1 != 0 {
                continue;
            }
            let needs_reset = match &self.slots[level] {
                None => true,
                Some(record) if record.mlayer_id.is_none() => true,
                Some(record) => record.mlayer_id.is_some_and(|m| {
                    presence
                        .is_some_and(|p| p.is_present(EmbeddedLayerId::from_bits(m), obu_mlayer_id))
                }),
            };
            if needs_reset {
                self.slots[level] = None;
                self.availability_poisoned &= !(1u16 << level);
            }
        }
    }

    /// Poisons unprotected levels when a SWITCH/RAS reset could not be confirmed.
    pub const fn poison_unconfirmed_reset(&mut self) {
        let mut level = 0;
        while level < NUM_CUSTOM_QMS {
            if (self.qm_protected >> level) & 1 == 0 {
                self.availability_poisoned |= 1u16 << level;
            }
            level += 1;
        }
    }

    /// Returns whether `level` is poisoned.
    #[must_use]
    pub const fn is_poisoned(&self, level: usize) -> bool {
        level < NUM_CUSTOM_QMS && (self.availability_poisoned >> level) & 1 != 0
    }

    /// Checks a QM OBU against the between-frame window before applying it.
    #[must_use]
    pub const fn check_observe(&self, qm: &QuantizerMatrixObu) -> Option<QmObserveViolation> {
        if qm.qm_bit_map == 0 {
            return if self.obu_seen_since_frame {
                Some(QmObserveViolation::DuplicateResetBetweenFrames)
            } else {
                None
            };
        }
        let overlap = self.seen_since_frame & qm.qm_bit_map;
        if overlap != 0 {
            Some(QmObserveViolation::DuplicateLevelBetweenFrames {
                overlap_mask: overlap,
            })
        } else {
            None
        }
    }

    /// Applies `qm` to the slot table, constructing each user payload via `make_reset` / `make_level`.
    pub fn apply_qm(
        &mut self,
        mlayer: EmbeddedLayerId,
        tlayer: TemporalLayerId,
        qm: &QuantizerMatrixObu,
        mut make_reset: impl FnMut() -> U,
        mut make_level: impl FnMut(&QuantizerMatrixLevel) -> U,
    ) {
        self.obu_seen_since_frame = true;
        if qm.qm_bit_map == 0 {
            for slot in &mut self.slots {
                *slot = Some(QmSlotRecord {
                    mlayer_id: None,
                    tlayer_id: None,
                    data_present: false,
                    num_planes: qm.num_planes,
                    payload: make_reset(),
                });
            }
            self.availability_poisoned = 0;
            self.qm_protected = (1u16 << NUM_CUSTOM_QMS) - 1;
            return;
        }
        self.seen_since_frame |= qm.qm_bit_map;
        for level in &qm.levels {
            let index = usize::from(level.level);
            if index < NUM_CUSTOM_QMS {
                self.slots[index] = Some(QmSlotRecord {
                    mlayer_id: Some(mlayer.get()),
                    tlayer_id: Some(tlayer.get()),
                    data_present: !level.is_default,
                    num_planes: qm.num_planes,
                    payload: make_level(level),
                });
                self.availability_poisoned &= !(1u16 << index);
                self.qm_protected |= 1u16 << index;
            }
        }
    }

    /// Validates `setup_qm` custom level references, returning the bitmask of available referenced levels.
    pub fn check_frame_qm_refs(
        &self,
        setup_qm: &SetupQmParams,
        sequence: &SequenceHeader,
        frame_mlayer: EmbeddedLayerId,
        frame_tlayer: TemporalLayerId,
        check_availability: bool,
        mut on_violation: impl FnMut(FrameQmViolation),
    ) -> u16 {
        if !setup_qm.using_qmatrix {
            return 0;
        }
        let num_planes: u8 = if sequence.general.chroma_format_idc.is_monochrome() {
            1
        } else {
            3
        };
        let qm_num = usize::from(setup_qm.pic_qm_num_minus_1) + 1;
        let mut referenced_mask = 0u16;
        for set in setup_qm.levels.iter().take(qm_num) {
            for level in [set.qm_y, set.qm_u, set.qm_v]
                .into_iter()
                .take(usize::from(num_planes))
            {
                if usize::from(level) < NUM_CUSTOM_QMS {
                    referenced_mask |= 1u16 << level;
                }
            }
        }
        let mut available_mask = 0u16;
        let mut rem = referenced_mask;
        while rem != 0 {
            let level = rem.trailing_zeros() as usize;
            rem &= rem - 1;
            if self.is_poisoned(level) {
                continue;
            }
            let Some(record) = self.slots[level].as_ref() else {
                if check_availability {
                    on_violation(FrameQmViolation::LevelUnavailable { level });
                }
                continue;
            };
            if record.num_planes != num_planes {
                on_violation(FrameQmViolation::PlaneCountMismatch {
                    level,
                    recorded: record.num_planes,
                    expected: num_planes,
                });
            }
            if let Some(qm_mlayer) = record.mlayer_id {
                let general = &sequence.general;
                if !general
                    .mlayer_dependency_map
                    .depends_on(frame_mlayer, EmbeddedLayerId::from_bits(qm_mlayer))
                {
                    on_violation(FrameQmViolation::MlayerDependencyMissing { level, qm_mlayer });
                }
                if let Some(qm_tlayer) = record.tlayer_id
                    && !general.tlayer_dependency_map.depends_on(
                        frame_mlayer,
                        frame_tlayer,
                        TemporalLayerId::from_bits(qm_tlayer),
                    )
                {
                    on_violation(FrameQmViolation::TlayerDependencyMissing { level, qm_tlayer });
                }
            }
            available_mask |= 1u16 << level;
        }
        available_mask
    }
}

/// Failure reason when resolving a frame's referenced multi-frame header (§ 7.3.8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MfhResolveError {
    /// No MFH record is stored for `mfh_id`.
    Unavailable,
    /// Stored MFH references a different sequence header than the active one.
    SequenceMismatch,
    /// Stored MFH violates `MLayerDependencyMap` or `TLayerDependencyMap`.
    LayerDependency,
}

/// Shared 16-slot multi-frame header table (`0..MAX_MFH_NUM`).
#[derive(Debug, Clone)]
pub struct MfhSlotTable {
    slots: [Option<MultiFrameHeaderRecord>; MAX_MFH_NUM as usize],
}

impl Default for MfhSlotTable {
    fn default() -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
        }
    }
}

impl MfhSlotTable {
    /// Stores a [`MultiFrameHeaderRecord`] parsed from `obu` if `mfh_id` and `seq_header_id` are in range.
    pub fn save_from_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        mfh: &MultiFrameHeader,
    ) -> Option<MfhId> {
        if !mfh.mfh_id_in_range() {
            return None;
        }
        let id = usize::try_from(mfh.mfh_id()).ok()?;
        let seq_id = SequenceHeaderId::try_new(mfh.mfh_seq_header_id)?;
        let mfh_id = MfhId::from_raw(id as u32);
        self.slots[id] = Some(MultiFrameHeaderRecord {
            mfh_id,
            mfh_seq_header_id: seq_id,
            mfh_tlayer_id: obu.header.temporal_layer_id,
            mfh_mlayer_id: obu.header.embedded_layer_id,
            mfh_frame_size: mfh.mfh_frame_size,
            mfh_seg_info_present_flag: mfh.mfh_seg_info_present_flag,
            mfh_ext_seg_flag: mfh.mfh_ext_seg_flag,
            mfh_allow_seg_info_change: mfh.mfh_allow_seg_info_change,
            mfh_segment_info: mfh.segment_info,
            mfh_deblocking_filter_update: mfh.mfh_deblocking_filter_update,
            mfh_apply_deblocking_filter: mfh.mfh_apply_deblocking_filter,
            offset: obu.offset,
        });
        Some(mfh_id)
    }

    /// Stores a prebuilt record directly.
    pub fn insert(&mut self, record: MultiFrameHeaderRecord) {
        if let Some(slot) = self.slots.get_mut(record.mfh_id.get() as usize) {
            *slot = Some(record);
        }
    }

    /// Borrows the stored record for `id`, if available.
    #[must_use]
    pub fn get(&self, id: MfhId) -> Option<&MultiFrameHeaderRecord> {
        self.slots.get(id.get() as usize)?.as_ref()
    }

    /// Resolves `mfh_id` for a frame, checking availability, sequence match, and layer dependencies.
    ///
    /// # Errors
    /// Returns [`MfhResolveError`] if the slot is unavailable, targets another sequence header, or violates layer dependencies.
    pub fn resolve_for_frame(
        &self,
        mfh_id: MfhId,
        sequence: &SequenceHeader,
        frame_mlayer: EmbeddedLayerId,
        frame_tlayer: TemporalLayerId,
    ) -> Result<&MultiFrameHeaderRecord, MfhResolveError> {
        let record = self.get(mfh_id).ok_or(MfhResolveError::Unavailable)?;
        if record.mfh_seq_header_id != sequence.general.seq_header_id {
            return Err(MfhResolveError::SequenceMismatch);
        }
        if !sequence
            .general
            .mlayer_dependency_map
            .depends_on(frame_mlayer, record.mfh_mlayer_id)
            || !sequence.general.tlayer_dependency_map.depends_on(
                frame_mlayer,
                frame_tlayer,
                record.mfh_tlayer_id,
            )
        {
            return Err(MfhResolveError::LayerDependency);
        }
        Ok(record)
    }
}
