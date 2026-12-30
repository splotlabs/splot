// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Operating-point-set (OPS) availability, semantics, and layer-dependency closure (§ 6.10).

use crate::headers::operating_point_set::{OperatingPointSet, OpsMlayerInfo, OpsMlayerSource};
pub use crate::headers::sequence::layer_dependency::compute_decode_tlayer_masks;
use crate::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
use crate::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};
/// Maximum valid `ops_id` (`0..=15`).
pub const MAX_OPS_ID: u8 = 15;
/// Maximum valid operating point index (`0..=6`).
pub const MAX_OP_INDEX: u8 = 6;
/// Maximum inheritance hop count while resolving inherited operating-point masks.
pub const MAX_INHERITANCE_DEPTH: usize = 16;
pub_enums! {
    /// Typed § 6.10 operating-point-set conformance violation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum OpsViolation {
        /// `ops_reserved_2bits` of an OPS for one extended layer is not 0.
        LocalReservedBits {
            /// `obu_xlayer_id` of the OPS.
            xlayer_id: u8,
            /// Value of `ops_reserved_2bits`.
            bits: u8,
        },
        /// `ops_mlayer_info_idc` is the reserved value 3.
        ReservedMlayerInfoIdc {
            /// `ops_id` of the set.
            ops_id: u8,
        },
        /// `ops_data_size` is not the size of the operating point that follows it.
        PayloadSizeMismatch {
            /// `ops_id` of the set.
            ops_id: u8,
            /// Index of the operating point in the set.
            payload_index: u8,
            /// `ops_data_size`, in bytes.
            declared: u32,
            /// Bytes that the parsed syntax uses.
            computed: u32,
        },
        /// `ops_ptl_reserved_2bits` is not 0.
        PtlReservedBits {
            /// `ops_id` of the set.
            ops_id: u8,
            /// Index of the operating point in the set.
            payload_index: u8,
            /// Extended layer that the profile, tier and level are for.
            xlayer_id: u8,
            /// Value of `ops_ptl_reserved_2bits`.
            bits: u8,
        },
        /// The layer data refers to an operating point that is not available.
        InheritedOpIndexOutOfRange {
            /// `ops_id` of the set that contains the reference.
            ops_id: u8,
            /// Index of the operating point that contains the reference.
            payload_index: u8,
            /// Extended layer that the reference is for.
            xlayer_id: u8,
            /// `ops_embedded_ops_id`.
            ref_ops_id: u8,
            /// `ops_embedded_op_index`; an earlier point in the same set, or less than `ops_cnt` of another set.
            ref_op_index: u8,
        },
    }
}
pub_structs! {
    /// One explicitly signalled `ops_mlayer_info()` entry of an active OPS (§ 5.11.5).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OpsExplicitEntry {
        /// Index of the operating point in the set.
        pub payload_index: u8,
        /// Extended layer that `info` is for.
        pub xlayer_id: ExtendedLayerId,
        /// Embedded and temporal layers of the operating point.
        pub info: OpsMlayerInfo,
    }
}
/// Collects all explicitly signalled `ops_mlayer_info()` entries of `ops`.
pub fn ops_explicit_entries(ops: &OperatingPointSet) -> Vec<OpsExplicitEntry> {
    let mut entries = Vec::new();
    for payload in &ops.payloads {
        for entry in &payload.xlayer_entries {
            if let OpsMlayerSource::Explicit(info) = &entry.mlayer {
                entries.push(OpsExplicitEntry {
                    payload_index: payload.index,
                    xlayer_id: entry.xlayer_id,
                    info: info.clone(),
                });
            }
        }
    }
    entries
}
/// Validates locally checkable § 6.10 OPS semantics.
///
/// § 6.10.2 limits an `ops_embedded_op_index` of the same set to less than `j`, the extended layer
/// index. Its NOTE says that the rule ensures inheritance from a previously received operating
/// point, which only the operating point index `i` gives. This function applies `i`, as AVM does.
pub fn validate_ops_semantics(
    ops: &OperatingPointSet,
    mut prior_ops_cnt: impl FnMut(u8) -> Option<u8>,
    mut on_violation: impl FnMut(OpsViolation),
) {
    if ops.has_nonzero_local_reserved_bits() {
        on_violation(OpsViolation::LocalReservedBits {
            xlayer_id: ops.xlayer_id.get(),
            bits: ops.local_reserved_2bits.unwrap_or(0),
        });
    }
    if ops.has_reserved_mlayer_info_idc() {
        on_violation(OpsViolation::ReservedMlayerInfoIdc { ops_id: ops.ops_id });
    }
    for payload in &ops.payloads {
        if payload.has_size_mismatch() {
            on_violation(OpsViolation::PayloadSizeMismatch {
                ops_id: ops.ops_id,
                payload_index: payload.index,
                declared: payload.declared_size_bytes,
                computed: payload.computed_size_bytes,
            });
        }
        for entry in &payload.xlayer_entries {
            if let Some(ptl) = &entry.ptl_info
                && ptl.reserved_2bits != 0
            {
                on_violation(OpsViolation::PtlReservedBits {
                    ops_id: ops.ops_id,
                    payload_index: payload.index,
                    xlayer_id: entry.xlayer_id.get(),
                    bits: ptl.reserved_2bits,
                });
            }
            if let OpsMlayerSource::Inherited {
                embedded_ops_id,
                embedded_op_index,
            } = entry.mlayer
            {
                let bad = if embedded_ops_id == ops.ops_id {
                    embedded_op_index >= ops.ops_cnt || embedded_op_index >= payload.index
                } else {
                    prior_ops_cnt(embedded_ops_id).is_some_and(|cnt| embedded_op_index >= cnt)
                };
                if bad {
                    on_violation(OpsViolation::InheritedOpIndexOutOfRange {
                        ops_id: ops.ops_id,
                        payload_index: payload.index,
                        xlayer_id: entry.xlayer_id.get(),
                        ref_ops_id: embedded_ops_id,
                        ref_op_index: embedded_op_index,
                    });
                }
            }
        }
    }
}
/// Active operating point set store implementing § 6.10.1 reset/update and generation tracking.
#[derive(Debug, Clone)]
pub struct OpsStore<T> {
    records: Vec<(ExtendedLayerId, u8, T)>,
    global_reset_generation: u64,
    local_reset_generation: Vec<(ExtendedLayerId, u64)>,
    targeted_reset_generation: Vec<((ExtendedLayerId, u8), u64)>,
}
impl<T> Default for OpsStore<T> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            global_reset_generation: 0,
            local_reset_generation: Vec::new(),
            targeted_reset_generation: Vec::new(),
        }
    }
}
fn bump_gen<K: Eq>(entries: &mut Vec<(K, u64)>, key: K) {
    if let Some((_, count)) = entries.iter_mut().find(|(k, _)| *k == key) {
        *count += 1;
    } else {
        entries.push((key, 1));
    }
}
impl<T> OpsStore<T> {
    /// Applies one § 6.10.1 reset/define operation for `(xlayer, ops_id)`.
    pub fn apply(
        &mut self,
        xlayer: ExtendedLayerId,
        ops_id: u8,
        reset_flag: bool,
        record: Option<T>,
    ) {
        if reset_flag {
            if xlayer.is_global() {
                self.global_reset_generation += 1;
                self.records.clear();
            } else {
                bump_gen(&mut self.local_reset_generation, xlayer);
                self.records.retain(|(xl, _, _)| *xl != xlayer);
            }
        }
        if let Some(rec) = record {
            if let Some(slot) = self
                .records
                .iter_mut()
                .find(|(xl, id, _)| *xl == xlayer && *id == ops_id)
            {
                slot.2 = rec;
            } else {
                let pos = self
                    .records
                    .partition_point(|(xl, id, _)| (*xl, *id) < (xlayer, ops_id));
                self.records.insert(pos, (xlayer, ops_id, rec));
            }
        } else if !reset_flag {
            bump_gen(&mut self.targeted_reset_generation, (xlayer, ops_id));
            self.records
                .retain(|(xl, id, _)| !(*xl == xlayer && *id == ops_id));
        }
    }
    /// Clears all stored sets without advancing reset generations.
    pub fn clear(&mut self) {
        self.records.clear();
    }
    /// Looks up the active record for `(xlayer, ops_id)`.
    pub fn get(&self, xlayer: ExtendedLayerId, ops_id: u8) -> Option<&T> {
        self.records
            .iter()
            .find(|(xl, id, _)| *xl == xlayer && *id == ops_id)
            .map(|(_, _, rec)| rec)
    }
    /// Iterates active records in `xlayer`.
    pub fn records_for(&self, xlayer: ExtendedLayerId) -> impl Iterator<Item = &T> {
        self.records
            .iter()
            .filter(move |(xl, _, _)| *xl == xlayer)
            .map(|(_, _, rec)| rec)
    }
    /// Effective § 6.10.1 reset generation (global + layer local) for `xlayer`.
    pub fn effective_reset_generation(&self, xlayer: ExtendedLayerId) -> u64 {
        self.global_reset_generation
            + self
                .local_reset_generation
                .iter()
                .find(|(xl, _)| *xl == xlayer)
                .map_or(0, |(_, count)| *count)
    }
    /// Current § 6.10.1 targeted-reset generation for `(xlayer, ops_id)`.
    pub fn targeted_reset_generation(&self, xlayer: ExtendedLayerId, ops_id: u8) -> u64 {
        self.targeted_reset_generation
            .iter()
            .find(|(k, _)| *k == (xlayer, ops_id))
            .map_or(0, |(_, count)| *count)
    }
}
/// Converts an explicit [`OpsMlayerInfo`] into per-embedded-layer 4-bit temporal masks.
pub fn masks_from_ops_mlayer(info: &OpsMlayerInfo) -> [u8; 8] {
    let mut masks = [0u8; 8];
    for &(ml, tl_mask) in &info.tlayer_maps {
        if ml < 8 && (info.mlayer_map & (1u8 << ml)) != 0 {
            masks[usize::from(ml)] = tl_mask & 0x0F;
        }
    }
    masks
}
/// Resolves per-embedded-layer temporal masks following OPS inheritance chains.
pub fn resolve_entry_masks(
    sets: &OpsStore<OperatingPointSet>,
    key_xlayer: ExtendedLayerId,
    mut cur_ops_id: u8,
    mut cur_op_index: u8,
    target_xlayer: ExtendedLayerId,
) -> Option<[u8; 8]> {
    for _ in 0..MAX_INHERITANCE_DEPTH {
        let entry = sets
            .get(key_xlayer, cur_ops_id)?
            .payloads
            .get(usize::from(cur_op_index))?
            .xlayer_entries
            .iter()
            .find(|e| e.xlayer_id == target_xlayer)?;
        match &entry.mlayer {
            OpsMlayerSource::Absent => return Some([0x0F; 8]),
            OpsMlayerSource::Explicit(info) => return Some(masks_from_ops_mlayer(info)),
            OpsMlayerSource::Inherited {
                embedded_ops_id,
                embedded_op_index,
            } => {
                if *embedded_ops_id == cur_ops_id && *embedded_op_index >= cur_op_index {
                    return None;
                }
                (cur_ops_id, cur_op_index) = (*embedded_ops_id, *embedded_op_index);
            }
        }
    }
    None
}
fn closure_violation(limit: u8, mask: u8, depends_on: impl Fn(u8, u8) -> bool) -> Option<(u8, u8)> {
    for curr in 0u8..limit {
        if mask & (1u8 << curr) == 0 {
            continue;
        }
        for r in 0..curr {
            if depends_on(curr, r) && mask & (1u8 << r) == 0 {
                return Some((curr, r));
            }
        }
    }
    None
}
/// First `(curr, ref)` § 6.10.7 / § 6.8.9 embedded-layer closure violation.
pub fn mlayer_closure_violation(mask: u8, m_map: MLayerDependencyMap) -> Option<(u8, u8)> {
    closure_violation(8, mask, |c, r| {
        m_map.depends_on(EmbeddedLayerId::from_bits(c), EmbeddedLayerId::from_bits(r))
    })
}
/// First `(curr, ref)` § 6.10.7 / § 6.8.9 temporal-layer closure violation for `mlayer`.
pub fn tlayer_closure_violation(
    mlayer: u8,
    mask: u8,
    t_map: &TLayerDependencyMap,
) -> Option<(u8, u8)> {
    let ml = EmbeddedLayerId::from_bits(mlayer);
    closure_violation(4, mask, |c, r| {
        t_map.depends_on(
            ml,
            TemporalLayerId::from_bits(c),
            TemporalLayerId::from_bits(r),
        )
    })
}
