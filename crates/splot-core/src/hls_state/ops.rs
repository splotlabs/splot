// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Operating-point-set (OPS) availability, semantics, and layer-dependency closure (§ 6.10).

use std::collections::BTreeMap;

use crate::headers::operating_point_set::{OperatingPointSet, OpsMlayerInfo, OpsMlayerSource};
use crate::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
use crate::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

/// Maximum valid `ops_id` (`0..=15`).
pub const MAX_OPS_ID: u8 = 15;
/// Maximum valid operating point index (`0..=6`).
pub const MAX_OP_INDEX: u8 = 6;
/// Maximum inheritance hop count while resolving inherited operating-point masks.
pub const MAX_INHERITANCE_DEPTH: usize = 16;

/// Typed § 6.10 operating-point-set conformance violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpsViolation {
    /// Local OPS has non-zero `ops_reserved_2bits` (§ 6.10.2).
    LocalReservedBits {
        /// Extended layer carrying the local OPS.
        xlayer_id: u8,
        /// Non-zero reserved bits value.
        bits: u8,
    },
    /// Global OPS signals reserved `ops_mlayer_info_idc == 3` (§ 6.10.2).
    ReservedMlayerInfoIdc {
        /// Identifier of the offending OPS.
        ops_id: u8,
    },
    /// Declared `ops_data_size` disagrees with parsed payload bytes (§ 6.10.2).
    PayloadSizeMismatch {
        /// Identifier of the offending OPS.
        ops_id: u8,
        /// Operating-point payload index.
        payload_index: u8,
        /// Declared byte length.
        declared: u32,
        /// Parsed byte length.
        computed: u32,
    },
    /// Non-zero `ops_ptl_reserved_2bits` (§ 6.10.4).
    PtlReservedBits {
        /// Identifier of the offending OPS.
        ops_id: u8,
        /// Operating-point payload index.
        payload_index: u8,
        /// Extended layer index within the payload.
        xlayer_id: u8,
        /// Non-zero reserved bits value.
        bits: u8,
    },
    /// Inherited `ops_embedded_op_index` is out of range (§ 6.10.2).
    InheritedOpIndexOutOfRange {
        /// Identifier of the defining OPS.
        ops_id: u8,
        /// Operating-point payload index.
        payload_index: u8,
        /// Included extended layer id.
        xlayer_id: u8,
        /// Referenced `ops_embedded_ops_id`.
        ref_ops_id: u8,
        /// Referenced `ops_embedded_op_index`.
        ref_op_index: u8,
    },
}

/// One explicitly signalled `ops_mlayer_info()` entry of an active OPS (§ 5.11.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsExplicitEntry {
    /// Operating-point payload index (`opIndex`).
    pub payload_index: u8,
    /// Included extended layer (`xLId`).
    pub xlayer_id: ExtendedLayerId,
    /// `ops_mlayer_map` and per-layer `ops_tlayer_map`s.
    pub info: OpsMlayerInfo,
}

/// Collects all explicitly signalled `ops_mlayer_info()` entries of `ops`.
#[must_use]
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

/// Validates locally checkable § 6.10 OPS semantics, invoking `on_violation` for each violation.
///
/// `prior_ops_cnt` resolves `ops_cnt` for cross-OPS references (`ref_ops_id != ops.ops_id`).
/// `self_limit_is_xlayer` selects whether self-inheritance checks against `entry.xlayer_id`
/// (`true`, validator § 6.10.2 interpretation) or `payload.index` (`false`, decoder planner).
pub fn validate_ops_semantics(
    ops: &OperatingPointSet,
    self_limit_is_xlayer: bool,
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
                let out_of_range = if embedded_ops_id == ops.ops_id {
                    let limit = if self_limit_is_xlayer {
                        entry.xlayer_id.get()
                    } else {
                        payload.index
                    };
                    embedded_op_index >= ops.ops_cnt || embedded_op_index >= limit
                } else {
                    prior_ops_cnt(embedded_ops_id).is_some_and(|cnt| embedded_op_index >= cnt)
                };
                if out_of_range {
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
    by_xlayer: BTreeMap<ExtendedLayerId, BTreeMap<u8, T>>,
    global_reset_generation: u64,
    local_reset_generation: BTreeMap<ExtendedLayerId, u64>,
    targeted_reset_generation: BTreeMap<(ExtendedLayerId, u8), u64>,
}

impl<T> Default for OpsStore<T> {
    fn default() -> Self {
        Self {
            by_xlayer: BTreeMap::new(),
            global_reset_generation: 0,
            local_reset_generation: BTreeMap::new(),
            targeted_reset_generation: BTreeMap::new(),
        }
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
                self.by_xlayer.clear();
            } else {
                *self.local_reset_generation.entry(xlayer).or_default() += 1;
                self.by_xlayer.remove(&xlayer);
            }
            if let Some(record) = record {
                self.by_xlayer
                    .entry(xlayer)
                    .or_default()
                    .insert(ops_id, record);
            }
        } else if let Some(record) = record {
            self.by_xlayer
                .entry(xlayer)
                .or_default()
                .insert(ops_id, record);
        } else {
            *self
                .targeted_reset_generation
                .entry((xlayer, ops_id))
                .or_default() += 1;
            let now_empty = self.by_xlayer.get_mut(&xlayer).is_some_and(|map| {
                map.remove(&ops_id);
                map.is_empty()
            });
            if now_empty {
                self.by_xlayer.remove(&xlayer);
            }
        }
    }

    /// Clears all stored sets without advancing reset generations.
    pub fn clear(&mut self) {
        self.by_xlayer.clear();
    }

    /// Looks up the active record for `(xlayer, ops_id)`.
    #[must_use]
    pub fn get(&self, xlayer: ExtendedLayerId, ops_id: u8) -> Option<&T> {
        self.by_xlayer.get(&xlayer).and_then(|map| map.get(&ops_id))
    }

    /// Iterates active records in `xlayer`.
    pub fn records_for(&self, xlayer: ExtendedLayerId) -> impl Iterator<Item = &T> {
        self.by_xlayer
            .get(&xlayer)
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    /// Effective § 6.10.1 reset generation (global + layer local) for `xlayer`.
    #[must_use]
    pub fn effective_reset_generation(&self, xlayer: ExtendedLayerId) -> u64 {
        self.global_reset_generation
            + self
                .local_reset_generation
                .get(&xlayer)
                .copied()
                .unwrap_or(0)
    }

    /// Current § 6.10.1 targeted-reset generation for `(xlayer, ops_id)`.
    #[must_use]
    pub fn targeted_reset_generation(&self, xlayer: ExtendedLayerId, ops_id: u8) -> u64 {
        self.targeted_reset_generation
            .get(&(xlayer, ops_id))
            .copied()
            .unwrap_or(0)
    }
}

/// Converts an explicit [`OpsMlayerInfo`] into per-embedded-layer 4-bit temporal masks.
#[must_use]
pub fn masks_from_ops_mlayer(info: &OpsMlayerInfo) -> [u8; 8] {
    let mut masks = [0u8; 8];
    for &(mlayer, tlayer_mask) in &info.tlayer_maps {
        if mlayer < 8 && (info.mlayer_map & (1u8 << mlayer)) != 0 {
            masks[usize::from(mlayer)] = tlayer_mask & 0x0F;
        }
    }
    masks
}

/// Resolves per-embedded-layer temporal masks for `(key_xlayer, ops_id, op_index, target_xlayer)`
/// following OPS inheritance chains up to [`MAX_INHERITANCE_DEPTH`].
#[must_use]
pub fn resolve_entry_masks(
    sets: &OpsStore<OperatingPointSet>,
    key_xlayer: ExtendedLayerId,
    mut cur_ops_id: u8,
    mut cur_op_index: u8,
    target_xlayer: ExtendedLayerId,
) -> Option<[u8; 8]> {
    for _ in 0..MAX_INHERITANCE_DEPTH {
        let ops = sets.get(key_xlayer, cur_ops_id)?;
        let payload = ops.payloads.get(usize::from(cur_op_index))?;
        let entry = payload
            .xlayer_entries
            .iter()
            .find(|entry| entry.xlayer_id == target_xlayer)?;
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
                cur_ops_id = *embedded_ops_id;
                cur_op_index = *embedded_op_index;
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
        for reference in 0..curr {
            if depends_on(curr, reference) && mask & (1u8 << reference) == 0 {
                return Some((curr, reference));
            }
        }
    }
    None
}

/// Returns the first `(curr, ref)` § 6.10.7 / § 6.8.9 embedded-layer closure violation.
#[must_use]
pub fn mlayer_closure_violation(mask: u8, m_map: MLayerDependencyMap) -> Option<(u8, u8)> {
    closure_violation(8, mask, |curr, reference| {
        m_map.depends_on(
            EmbeddedLayerId::from_bits(curr),
            EmbeddedLayerId::from_bits(reference),
        )
    })
}

/// Returns the first `(curr, ref)` § 6.10.7 / § 6.8.9 temporal-layer closure violation for `mlayer`.
#[must_use]
pub fn tlayer_closure_violation(
    mlayer: u8,
    mask: u8,
    t_map: &TLayerDependencyMap,
) -> Option<(u8, u8)> {
    let mlayer = EmbeddedLayerId::from_bits(mlayer);
    closure_violation(4, mask, |curr, reference| {
        t_map.depends_on(
            mlayer,
            TemporalLayerId::from_bits(curr),
            TemporalLayerId::from_bits(reference),
        )
    })
}

/// Computes the transitive decode temporal-layer masks required to output `output_tlayer_masks`.
#[must_use]
pub fn compute_decode_tlayer_masks(
    output_tlayer_masks: [u8; 8],
    max_mlayer_id: EmbeddedLayerId,
    max_tlayer_id: TemporalLayerId,
    m_map: MLayerDependencyMap,
    t_map: &TLayerDependencyMap,
) -> [u8; 8] {
    let mut decode_masks = output_tlayer_masks;
    let max_m = max_mlayer_id.get().min(7);
    let max_t = max_tlayer_id.get().min(3);
    loop {
        let mut changed = false;
        for curr_m in 0..=max_m {
            let m_mask = decode_masks[usize::from(curr_m)];
            if m_mask == 0 {
                continue;
            }
            let curr_m_id = EmbeddedLayerId::from_bits(curr_m);
            for curr_t in 0..=max_t {
                if (m_mask & (1u8 << curr_t)) == 0 {
                    continue;
                }
                let curr_t_id = TemporalLayerId::from_bits(curr_t);
                for ref_m in 0..=curr_m {
                    if !m_map.depends_on(curr_m_id, EmbeddedLayerId::from_bits(ref_m)) {
                        continue;
                    }
                    for ref_t in 0..=max_t {
                        let ref_bit = 1u8 << ref_t;
                        if (decode_masks[usize::from(ref_m)] & ref_bit) == 0
                            && t_map.depends_on(
                                curr_m_id,
                                curr_t_id,
                                TemporalLayerId::from_bits(ref_t),
                            )
                        {
                            decode_masks[usize::from(ref_m)] |= ref_bit;
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    decode_masks
}
