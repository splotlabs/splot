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
/// `muh_layer_idc == 1`: all embedded layers in scope (§ 6.16.3).
pub const METADATA_LAYER_GLOBAL: u8 = 1;
/// `muh_layer_idc == 2`: carrying OBU's embedded layer (§ 6.16.3).
pub const METADATA_LAYER_CURRENT: u8 = 2;
/// `muh_layer_idc == 3`: explicit layer bitmaps (§ 6.16.3).
pub const METADATA_LAYER_VALUES: u8 = 3;
pub_enums! {
    /// Persistence scope of a metadata unit (`muh_persistence_idc`; AV2 § 6.16.3).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum MetadataPersistence { Global, Basic, No, Enhanced, Reserved }
    /// Parsed metadata store or cancel action from an `OBU_METADATA_*`.
    #[derive(Clone, Debug)]
    pub enum MetadataAction {
        Cancel(MetadataType),
        Store {
            layer_idc: u8, persistence_idc: u8, source_mlayer: EmbeddedLayerId,
            xlayer_map: Option<u32>, mlayer_maps: Vec<u8>, unit: MetadataUnit,
        },
    }
    /// Violation detected when observing an `OBU_QUANTIZATION_MATRIX` (§ 6.12).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum QmObserveViolation {
        DuplicateResetBetweenFrames,
        DuplicateLevelBetweenFrames { overlap_mask: u16 },
    }
    /// Violation detected when checking a frame's `setup_qm_params()` references (§ 6.17.6.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FrameQmViolation {
        LevelUnavailable { level: usize },
        PlaneCountMismatch { level: usize, recorded: u8, expected: u8 },
        MlayerDependencyMissing { level: usize, qm_mlayer: u8 },
        TlayerDependencyMissing { level: usize, qm_tlayer: u8 },
    }
    /// Failure reason when resolving a frame's referenced multi-frame header (§ 7.3.8.7).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MfhResolveError { Unavailable, SequenceMismatch, LayerDependency }
}
pub_structs! {
    /// One retained metadata item inside [`MetadataScopeStore`].
    #[derive(Clone, Debug)]
    pub struct ActiveMetadata {
        pub unit: MetadataUnit, pub persistence: MetadataPersistence, pub persistence_idc: u8,
        pub layer_idc: u8, pub source_mlayer: EmbeddedLayerId, pub xlayer_map: Option<u32>,
        pub mlayer_maps: Vec<u8>, pub tu_index: u64,
    }
    /// Per-xlayer content-interpretation state with § 6.14 constancy and § 7.3.8.11 inheritance.
    #[derive(Clone, Debug, Default)]
    pub struct ContentInterpretationState {
        pub active: [Option<ContentInterpretation>; 8],
        pub in_current_tu: [Option<ContentInterpretation>; 8],
        pub inheritance: Option<(MLayerPresenceMap, u64)>,
    }
}
impl MetadataPersistence {
    /// Decodes a raw `muh_persistence_idc` value.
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
impl ActiveMetadata {
    fn same_scope(&self, other: &Self) -> bool {
        (self.layer_idc, self.source_mlayer, self.xlayer_map)
            == (other.layer_idc, other.source_mlayer, other.xlayer_map)
            && self.mlayer_maps == other.mlayer_maps
    }
    /// Returns `true` when this item applies to `mlayer` in a per-xlayer store.
    pub fn applies_to_layer(&self, mlayer: EmbeddedLayerId) -> bool {
        match self.layer_idc {
            0 | METADATA_LAYER_GLOBAL => true,
            METADATA_LAYER_CURRENT => self.source_mlayer == mlayer,
            METADATA_LAYER_VALUES => self
                .mlayer_maps
                .first()
                .is_some_and(|&m| m & (1u8 << mlayer.get()) != 0),
            _ => false,
        }
    }
    /// Converts this retained item back into a [`MetadataAction::Store`].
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
/// Shared metadata persistence store for global scope or one extended layer.
#[derive(Clone, Debug, Default)]
pub struct MetadataScopeStore {
    items: Vec<ActiveMetadata>,
}
impl MetadataScopeStore {
    /// Borrows all currently retained metadata items.
    pub fn items(&self) -> &[ActiveMetadata] {
        &self.items
    }
    /// Returns `true` when no items are retained.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    /// Number of retained metadata items.
    pub fn len(&self) -> usize {
        self.items.len()
    }
    /// Drops `No`-persistence items at the start of a new temporal unit.
    pub fn expire_no_persistence(&mut self) {
        self.items
            .retain(|i| i.persistence != MetadataPersistence::No);
    }
    /// Drops items stored prior to `tu_index` at a CVS start.
    pub fn prune_before_tu(&mut self, tu_index: u64) {
        self.items.retain(|i| i.tu_index == tu_index);
    }
    /// Cancels all non-global items matching `metadata_type`.
    pub fn cancel(&mut self, metadata_type: MetadataType) {
        self.items.retain(|i| {
            i.unit.metadata_type != metadata_type || i.persistence == MetadataPersistence::Global
        });
    }
    /// Applies a global-scope [`MetadataAction`] at `tu_index`.
    pub fn apply_global(&mut self, action: &MetadataAction, tu_index: u64) {
        match action {
            MetadataAction::Cancel(ty) => self.cancel(*ty),
            MetadataAction::Store {
                layer_idc,
                persistence_idc,
                source_mlayer,
                xlayer_map,
                mlayer_maps,
                unit,
            } => {
                self.insert(ActiveMetadata {
                    unit: unit.clone(),
                    persistence: MetadataPersistence::from_idc(*persistence_idc),
                    persistence_idc: *persistence_idc,
                    layer_idc: *layer_idc,
                    source_mlayer: *source_mlayer,
                    xlayer_map: *xlayer_map,
                    mlayer_maps: mlayer_maps.clone(),
                    tu_index,
                });
            }
        }
    }
    /// Applies `action` from `source_xlayer` into a per-xlayer store for `active_xlayer`.
    pub fn apply_for_xlayer(
        &mut self,
        active_xlayer: ExtendedLayerId,
        source_xlayer: ExtendedLayerId,
        action: MetadataAction,
        tu_index: u64,
    ) {
        match action {
            MetadataAction::Cancel(ty)
                if source_xlayer.is_global() || source_xlayer == active_xlayer =>
            {
                self.cancel(ty);
            }
            MetadataAction::Cancel(_) => {}
            MetadataAction::Store {
                layer_idc,
                persistence_idc,
                source_mlayer,
                xlayer_map,
                mlayer_maps,
                unit,
            } => {
                let projected = if source_xlayer.is_global()
                    && let Some(map) = xlayer_map
                {
                    let mask = 1u32 << u32::from(active_xlayer.get());
                    if map & mask == 0 {
                        return;
                    }
                    mlayer_maps
                        .get((map & (mask - 1)).count_ones() as usize)
                        .copied()
                } else {
                    mlayer_maps.first().copied()
                };
                self.insert_layer_entry(
                    layer_idc,
                    persistence_idc,
                    source_mlayer,
                    projected,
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
    fn insert(&mut self, cand: ActiveMetadata) {
        match cand.persistence {
            MetadataPersistence::Global => self.items.retain(|e| {
                e.unit.metadata_type != cand.unit.metadata_type
                    || e.persistence != MetadataPersistence::Global
            }),
            MetadataPersistence::Basic | MetadataPersistence::Enhanced => self.items.retain(|e| {
                e.unit.metadata_type != cand.unit.metadata_type
                    || e.persistence == MetadataPersistence::Global
                    || !e.same_scope(&cand)
            }),
            MetadataPersistence::No | MetadataPersistence::Reserved => {}
        }
        self.items.push(cand);
    }
    /// Collects all metadata units applicable to `mlayer` and expires applied `No`-persistence units.
    pub fn snapshot_and_expire(&mut self, mlayer: EmbeddedLayerId) -> Vec<MetadataUnit> {
        let out = self
            .items
            .iter()
            .filter(|u| u.applies_to_layer(mlayer))
            .map(|u| u.unit.clone())
            .collect();
        self.items
            .retain(|u| u.persistence != MetadataPersistence::No || !u.applies_to_layer(mlayer));
        out
    }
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
        if self
            .in_current_tu
            .get(idx)
            .copied()
            .flatten()
            .is_some_and(|e| e.information_differs(&content))
        {
            return false;
        }
        if let Some(slot) = self.in_current_tu.get_mut(idx) {
            *slot = Some(content);
        }
        true
    }
    /// Applies CVS-start reset or non-CVS § 6.14 constancy check for a frame in `mlayer`.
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
    pub fn effective(&self, mlayer: EmbeddedLayerId) -> Option<ContentInterpretation> {
        if let Some(c) = self
            .active
            .get(usize::from(mlayer.get()))
            .copied()
            .flatten()
        {
            return Some(c);
        }
        let (presence, _) = self.inheritance.as_ref()?;
        let sources =
            presence.content_interpretation_sources(self.active.each_ref().map(Option::is_some));
        let mut layer = mlayer;
        loop {
            let src = sources.get(usize::from(layer.get())).copied().flatten()?;
            if src == layer {
                return self.active[usize::from(layer.get())];
            }
            layer = src;
        }
    }
}
/// One custom quantizer-matrix slot record (`0..NUM_CUSTOM_QMS`).
#[derive(Clone, Debug)]
pub struct QmSlotRecord<U = ()> {
    /// `QmMLayerId[level]`.
    pub mlayer_id: Option<u8>,
    /// `QmTLayerId[level]`.
    pub tlayer_id: Option<u8>,
    /// `QmDataPresent[level]`.
    pub data_present: bool,
    /// `QmNumPlanes[level]`.
    pub num_planes: u8,
    /// Consumer payload.
    pub payload: U,
}
/// Shared 15-slot quantizer-matrix availability, protection, and poison state machine (§ 6.12).
#[derive(Clone, Debug)]
pub struct QmSlotTable<U = ()> {
    /// Per-level availability records (`0..NUM_CUSTOM_QMS`).
    pub slots: [Option<QmSlotRecord<U>>; NUM_CUSTOM_QMS],
    /// `QmProtected[level]` bitmap for the current temporal unit.
    pub qm_protected: u16,
    /// Levels specified since the last coded frame.
    pub seen_since_frame: u16,
    /// Whether any QM OBU was observed since the last coded frame.
    pub obu_seen_since_frame: bool,
    /// Levels poisoned by an unconfirmed SWITCH/RAS reset.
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
        (self.seen_since_frame, self.obu_seen_since_frame) = (0, false);
    }
    /// Clears `QmProtected` at a temporal delimiter (§ 5.5).
    pub const fn clear_protected(&mut self) {
        self.qm_protected = 0;
    }
    /// Clears unprotected levels at a CLK/OLK key-frame reset (§ 5.18.2).
    pub fn reset_for_key(&mut self) {
        for lvl in 0..NUM_CUSTOM_QMS {
            if (self.qm_protected >> lvl) & 1 == 0 {
                self.slots[lvl] = None;
                self.availability_poisoned &= !(1u16 << lvl);
            }
        }
    }
    /// Applies a confirmed SWITCH/RAS reset using `presence` (§ 5.18.2).
    pub fn reset_for_switch_or_ras(
        &mut self,
        obu_mlayer_id: EmbeddedLayerId,
        presence: Option<&MLayerPresenceMap>,
    ) {
        for lvl in 0..NUM_CUSTOM_QMS {
            if (self.qm_protected >> lvl) & 1 != 0 {
                continue;
            }
            let needs_reset = match &self.slots[lvl] {
                None => true,
                Some(r) => r.mlayer_id.is_none_or(|m| {
                    presence
                        .is_some_and(|p| p.is_present(EmbeddedLayerId::from_bits(m), obu_mlayer_id))
                }),
            };
            if needs_reset {
                self.slots[lvl] = None;
                self.availability_poisoned &= !(1u16 << lvl);
            }
        }
    }
    /// Poisons unprotected levels when a SWITCH/RAS reset could not be confirmed.
    pub const fn poison_unconfirmed_reset(&mut self) {
        self.availability_poisoned |= !self.qm_protected & ((1u16 << NUM_CUSTOM_QMS) - 1);
    }
    /// Returns whether `level` is poisoned.
    pub const fn is_poisoned(&self, level: usize) -> bool {
        level < NUM_CUSTOM_QMS && (self.availability_poisoned >> level) & 1 != 0
    }
    /// Checks a QM OBU against the between-frame window before applying it.
    pub const fn check_observe(&self, qm: &QuantizerMatrixObu) -> Option<QmObserveViolation> {
        if qm.qm_bit_map == 0 {
            return if self.obu_seen_since_frame {
                Some(QmObserveViolation::DuplicateResetBetweenFrames)
            } else {
                None
            };
        }
        let overlap_mask = self.seen_since_frame & qm.qm_bit_map;
        if overlap_mask != 0 {
            Some(QmObserveViolation::DuplicateLevelBetweenFrames { overlap_mask })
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
            (self.availability_poisoned, self.qm_protected) = (0, (1u16 << NUM_CUSTOM_QMS) - 1);
            return;
        }
        self.seen_since_frame |= qm.qm_bit_map;
        for level in &qm.levels {
            let idx = usize::from(level.level);
            if idx < NUM_CUSTOM_QMS {
                self.slots[idx] = Some(QmSlotRecord {
                    mlayer_id: Some(mlayer.get()),
                    tlayer_id: Some(tlayer.get()),
                    data_present: !level.is_default,
                    num_planes: qm.num_planes,
                    payload: make_level(level),
                });
                self.availability_poisoned &= !(1u16 << idx);
                self.qm_protected |= 1u16 << idx;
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
        let (num_planes, qm_num) = (
            sequence.num_planes(),
            usize::from(setup_qm.pic_qm_num_minus_1) + 1,
        );
        let mut ref_mask = 0u16;
        for set in setup_qm.levels.iter().take(qm_num) {
            for level in [set.qm_y, set.qm_u, set.qm_v]
                .into_iter()
                .take(usize::from(num_planes))
            {
                if usize::from(level) < NUM_CUSTOM_QMS {
                    ref_mask |= 1u16 << level;
                }
            }
        }
        let (mut avail, mut rem) = (0u16, ref_mask);
        while rem != 0 {
            let level = rem.trailing_zeros() as usize;
            rem &= rem - 1;
            if self.is_poisoned(level) {
                continue;
            }
            let Some(rec) = self.slots[level].as_ref() else {
                if check_availability {
                    on_violation(FrameQmViolation::LevelUnavailable { level });
                }
                continue;
            };
            if rec.num_planes != num_planes {
                on_violation(FrameQmViolation::PlaneCountMismatch {
                    level,
                    recorded: rec.num_planes,
                    expected: num_planes,
                });
            }
            if let Some(qm_mlayer) = rec.mlayer_id {
                let g = &sequence.general;
                if !g
                    .mlayer_dependency_map
                    .depends_on(frame_mlayer, EmbeddedLayerId::from_bits(qm_mlayer))
                {
                    on_violation(FrameQmViolation::MlayerDependencyMissing { level, qm_mlayer });
                }
                if let Some(qm_tlayer) = rec.tlayer_id
                    && !g.tlayer_dependency_map.depends_on(
                        frame_mlayer,
                        frame_tlayer,
                        TemporalLayerId::from_bits(qm_tlayer),
                    )
                {
                    on_violation(FrameQmViolation::TlayerDependencyMissing { level, qm_tlayer });
                }
            }
            avail |= 1u16 << level;
        }
        avail
    }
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
    /// Stores a [`MultiFrameHeaderRecord`] parsed from `obu` if ids are in range.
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
    pub fn get(&self, id: MfhId) -> Option<&MultiFrameHeaderRecord> {
        self.slots.get(id.get() as usize)?.as_ref()
    }
    /// Resolves `mfh_id` for a frame, checking availability, sequence match, and layer dependencies.
    ///
    /// # Errors
    /// Returns [`MfhResolveError`] on missing slot, sequence mismatch, or layer dependency violation.
    pub fn resolve_for_frame(
        &self,
        mfh_id: MfhId,
        sequence: &SequenceHeader,
        frame_mlayer: EmbeddedLayerId,
        frame_tlayer: TemporalLayerId,
    ) -> Result<&MultiFrameHeaderRecord, MfhResolveError> {
        let rec = self.get(mfh_id).ok_or(MfhResolveError::Unavailable)?;
        if rec.mfh_seq_header_id != sequence.general.seq_header_id {
            return Err(MfhResolveError::SequenceMismatch);
        }
        if !sequence
            .general
            .mlayer_dependency_map
            .depends_on(frame_mlayer, rec.mfh_mlayer_id)
            || !sequence.general.tlayer_dependency_map.depends_on(
                frame_mlayer,
                frame_tlayer,
                rec.mfh_tlayer_id,
            )
        {
            return Err(MfhResolveError::LayerDependency);
        }
        Ok(rec)
    }
}
