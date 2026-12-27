// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.4.1 sequence-header layer-dependency maps.

use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, TemporalLayerId};
/// `MAX_NUM_TLAYERS` used by sequence-header dependency maps (AV2 § 5.4.1).
pub const MAX_NUM_TLAYERS: usize = 4;
/// `MAX_NUM_MLAYERS` used by sequence-header dependency maps (AV2 § 5.4.1).
pub const MAX_NUM_MLAYERS: usize = 8;
/// Derived `MLayerDependencyMap[currLayer][refLayer]` (AV2 § 5.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MLayerDependencyMap([u8; MAX_NUM_MLAYERS]);
#[inline]
const fn layer_map_bit(
    rows: [u8; MAX_NUM_MLAYERS],
    row: EmbeddedLayerId,
    col: EmbeddedLayerId,
) -> bool {
    let (r, c) = (row.get() as usize, col.get());
    r < MAX_NUM_MLAYERS && c < MAX_NUM_MLAYERS as u8 && ((rows[r] >> c) & 1) != 0
}
impl MLayerDependencyMap {
    /// Builds the § 5.4.1 default fill over all `MAX_NUM_MLAYERS x MAX_NUM_MLAYERS` entries.
    pub fn default_for(max_mlayer_id: EmbeddedLayerId) -> Self {
        let max = usize::from(max_mlayer_id.get());
        Self(core::array::from_fn(|i| {
            if i <= max {
                u8::MAX >> (MAX_NUM_MLAYERS - 1 - i)
            } else {
                0
            }
        }))
    }
    /// Returns `MLayerDependencyMap[curr][reference]`.
    #[inline]
    pub fn depends_on(&self, curr: EmbeddedLayerId, reference: EmbeddedLayerId) -> bool {
        layer_map_bit(self.0, curr, reference)
    }
    pub(super) fn set(&mut self, curr_layer: u8, ref_layer: u8, value: bool) {
        if ref_layer < MAX_NUM_MLAYERS as u8
            && let Some(row) = self.0.get_mut(usize::from(curr_layer))
        {
            let mask = 1u8 << ref_layer;
            if value {
                *row |= mask;
            } else {
                *row &= !mask;
            }
        }
    }
    /// Derives `MLayerPresenceMap` (AV2 § 5.4.1): reflexive-transitive closure of dependencies.
    /// Each byte starts with its own layer present. A one in the low bit of each
    /// dependent byte copies the lower layers into that byte by multiplication.
    pub fn presence_map(&self) -> MLayerPresenceMap {
        let mut rows = u64::from_le_bytes(self.0) | 0x8040_2010_0804_0201;
        for layer in 1..MAX_NUM_MLAYERS - 1 {
            let inherited = (rows >> (8 * layer)) & ((1 << layer) - 1);
            let users =
                (rows >> layer) & (u64::from_le_bytes([1; MAX_NUM_MLAYERS]) << (8 * (layer + 1)));
            rows |= inherited * users;
        }
        MLayerPresenceMap(rows.to_le_bytes())
    }
}
/// Derived `MLayerPresenceMap[mlayerId][refMlayer]` (AV2 § 5.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MLayerPresenceMap([u8; MAX_NUM_MLAYERS]);
impl MLayerPresenceMap {
    /// Returns `MLayerPresenceMap[mlayer][reference]`.
    #[inline]
    pub fn is_present(&self, mlayer: EmbeddedLayerId, reference: EmbeddedLayerId) -> bool {
        layer_map_bit(self.0, mlayer, reference)
    }
    /// Returns the nearest source of content interpretation for each embedded layer.
    pub fn content_interpretation_sources(
        &self,
        declared: [bool; MAX_NUM_MLAYERS],
    ) -> [Option<EmbeddedLayerId>; MAX_NUM_MLAYERS] {
        std::array::from_fn(|layer| {
            if declared[layer] {
                Some(EmbeddedLayerId::from_bits(layer as u8))
            } else {
                let lower = self.0[layer] & ((1u8 << layer) - 1);
                (lower != 0).then(|| EmbeddedLayerId::from_bits(7 - lower.leading_zeros() as u8))
            }
        })
    }
}
/// Derived `TLayerDependencyMap[mLayer][currTLayer][refTLayer]` (AV2 § 5.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TLayerDependencyMap([u16; MAX_NUM_MLAYERS]);
impl TLayerDependencyMap {
    /// Builds the § 5.4.1 default fill over all `MAX_NUM_MLAYERS x MAX_NUM_TLAYERS^2` entries.
    /// Each nibble is a row of the triangular temporal dependency map.
    pub fn default_for(max_tlayer_id: TemporalLayerId, max_mlayer_id: EmbeddedLayerId) -> Self {
        let max_t = usize::from(max_tlayer_id.get()).min(MAX_NUM_TLAYERS - 1);
        let max_m = usize::from(max_mlayer_id.get());
        let plane = [0x1, 0x31, 0x731, 0xf731][max_t];
        Self(core::array::from_fn(|i| if i <= max_m { plane } else { 0 }))
    }
    /// Returns `TLayerDependencyMap[mlayer][curr][reference]`.
    #[inline]
    pub fn depends_on(
        &self,
        mlayer: EmbeddedLayerId,
        curr: TemporalLayerId,
        reference: TemporalLayerId,
    ) -> bool {
        let (c, r) = (curr.get(), reference.get());
        c < MAX_NUM_TLAYERS as u8
            && r < MAX_NUM_TLAYERS as u8
            && self
                .0
                .get(usize::from(mlayer.get()))
                .is_some_and(|&bits| (bits >> (c * MAX_NUM_TLAYERS as u8 + r)) & 1 != 0)
    }
    fn set(&mut self, m: u8, curr: u8, ref_t: u8, value: bool) {
        if curr < MAX_NUM_TLAYERS as u8
            && ref_t < MAX_NUM_TLAYERS as u8
            && let Some(plane) = self.0.get_mut(usize::from(m))
        {
            let mask = 1u16 << (curr * MAX_NUM_TLAYERS as u8 + ref_t);
            if value {
                *plane |= mask;
            } else {
                *plane &= !mask;
            }
        }
    }
    /// Returns whether `curr` transitively depends on `reference` in `mlayer` (reflexive).
    #[inline]
    pub fn transitively_depends_on(
        &self,
        mlayer: EmbeddedLayerId,
        curr: TemporalLayerId,
        reference: TemporalLayerId,
    ) -> bool {
        let (c, r) = (curr.get(), reference.get());
        if c >= MAX_NUM_TLAYERS as u8 || r >= MAX_NUM_TLAYERS as u8 {
            return false;
        }
        let Some(&plane) = self.0.get(usize::from(mlayer.get())) else {
            return false;
        };
        let mut reach = 1u8 << c;
        for _ in 0..MAX_NUM_TLAYERS - 1 {
            let mut next = reach;
            for u in 0..MAX_NUM_TLAYERS as u8 {
                if (reach >> u) & 1 != 0 {
                    next |= ((plane >> (u * MAX_NUM_TLAYERS as u8)) & 0xf) as u8;
                }
            }
            if next == reach {
                break;
            }
            reach = next;
        }
        (reach >> r) & 1 != 0
    }
}

/// Tracks `(mlayer, tlayer)` pairs inside a restricted `OBU_SWITCH` risk window (VCWG-G144).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchRiskWindow {
    layers: [u8; MAX_NUM_MLAYERS],
    olk_encountered: bool,
}

impl SwitchRiskWindow {
    /// Updates the window state for one coded frame or show-existing frame OBU.
    pub fn observe(
        &mut self,
        m_map: MLayerDependencyMap,
        t_map: &TLayerDependencyMap,
        obu_type: crate::types::ObuType,
        (mlayer, tlayer): (EmbeddedLayerId, TemporalLayerId),
        first_vcl_in_tu: bool,
        restricted_switch: bool,
    ) {
        use crate::types::ObuType;
        let regular_non_olk = matches!(
            obu_type,
            ObuType::RegularSef
                | ObuType::RegularTip
                | ObuType::Switch
                | ObuType::RasFrame
                | ObuType::BridgeFrame
                | ObuType::RegularTileGroup
        );
        let olk_ended = self.olk_encountered && regular_non_olk && first_vcl_in_tu;
        if matches!(obu_type, ObuType::ClosedLoopKey | ObuType::RasFrame) || olk_ended {
            self.layers = [0; MAX_NUM_MLAYERS];
            if obu_type == ObuType::ClosedLoopKey || olk_ended {
                self.olk_encountered = false;
            }
        }
        if obu_type == ObuType::OpenLoopKey {
            self.olk_encountered = true;
        }
        if obu_type == ObuType::Switch && restricted_switch {
            let presence = m_map.presence_map();
            for m in 0..MAX_NUM_MLAYERS as u8 {
                let ml = EmbeddedLayerId::from_bits(m);
                if !presence.is_present(ml, mlayer) {
                    continue;
                }
                for t in 0..MAX_NUM_TLAYERS as u8 {
                    let tl = TemporalLayerId::from_bits(t);
                    if t_map.transitively_depends_on(ml, tl, tlayer) {
                        self.layers[usize::from(m)] |= 1 << t;
                    }
                }
            }
        }
    }

    /// Returns whether `(mlayer, tlayer)` depends on a preceding restricted `OBU_SWITCH`.
    #[inline]
    pub const fn is_active(&self, mlayer: EmbeddedLayerId, tlayer: TemporalLayerId) -> bool {
        let (m, t) = (mlayer.get() as usize, tlayer.get());
        m < MAX_NUM_MLAYERS && t < MAX_NUM_TLAYERS as u8 && ((self.layers[m] >> t) & 1) != 0
    }
}

/// Computes the transitive decode temporal-layer masks required to output `output_tlayer_masks`.
/// Higher embedded layers only reference themselves or lower layers.
/// Each selected temporal layer enables one four-bit row in `ROWS`.
pub fn compute_decode_tlayer_masks(
    output_tlayer_masks: [u8; 8],
    max_mlayer_id: EmbeddedLayerId,
    max_tlayer_id: TemporalLayerId,
    m_map: MLayerDependencyMap,
    t_map: &TLayerDependencyMap,
) -> [u8; 8] {
    const ROWS: [u16; 16] = [
        0x0000, 0x000f, 0x00f0, 0x00ff, 0x0f00, 0x0f0f, 0x0ff0, 0x0fff, 0xf000, 0xf00f, 0xf0f0,
        0xf0ff, 0xff00, 0xff0f, 0xfff0, 0xffff,
    ];
    if (max_mlayer_id.get() | max_tlayer_id.get()) == 0 || output_tlayer_masks == [0; 8] {
        return output_tlayer_masks;
    }
    let mut masks = output_tlayer_masks;
    let valid = (2u8 << max_tlayer_id.get().min(3)) - 1;
    for cm in (0..=usize::from(max_mlayer_id.get().min(7))).rev() {
        let mut active = masks[cm] & valid;
        if active == 0 {
            continue;
        }
        let mut deps = m_map.0[cm] & (u8::MAX >> (7 - cm));
        let matrix = t_map.0[cm];
        let mut needed = 0;
        loop {
            let rows = matrix & ROWS[usize::from(active & 15)];
            let packed = rows | (rows >> 8);
            let row = (packed | (packed >> 4)) as u8 & valid;
            active = row & !(needed | masks[cm]);
            needed |= row;
            if deps & (1 << cm) == 0 || active == 0 {
                break;
            }
        }
        while deps != 0 {
            masks[deps.trailing_zeros() as usize] |= needed;
            deps &= deps - 1;
        }
    }
    masks
}

pub(super) struct DependencyMaps {
    pub(super) mlayer_dependency_present_flag: bool,
    pub(super) tlayer_dependency_present_flag: bool,
    pub(super) multi_tlayer_dependency_map_present_flag: bool,
    pub(super) mlayer_dependency_map: MLayerDependencyMap,
    pub(super) tlayer_dependency_map: TLayerDependencyMap,
}
pub(super) fn parse_dependency_maps<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    max_tlayer_id: TemporalLayerId,
    max_mlayer_id: EmbeddedLayerId,
) -> Result<DependencyMaps> {
    let mut mlayer_dependency_map = MLayerDependencyMap::default_for(max_mlayer_id);
    let mut tlayer_dependency_map = TLayerDependencyMap::default_for(max_tlayer_id, max_mlayer_id);
    let mlayer_dependency_present_flag = sr.read_flag_or(
        max_mlayer_id.get() > 0,
        "mlayer_dependency_present_flag",
        "max_mlayer_id == 0",
        false,
    )?;
    if mlayer_dependency_present_flag {
        for curr_layer in 1..=max_mlayer_id.get() {
            sr.in_loop_item("curr_layer", usize::from(curr_layer), |sr| {
                for ref_layer in (0..=curr_layer).rev() {
                    let bit = sr.in_loop_item("ref_layer", usize::from(ref_layer), |sr| {
                        sr.read_flag("mlayer_dependency_map")
                    })?;
                    mlayer_dependency_map.set(curr_layer, ref_layer, bit);
                }
                Ok(())
            })?;
        }
    }
    let tlayer_dependency_present_flag = sr.read_flag_or(
        max_tlayer_id.get() > 0,
        "tlayer_dependency_present_flag",
        "max_tlayer_id == 0",
        false,
    )?;
    let mut multi_tlayer_dependency_map_present_flag = false;
    if tlayer_dependency_present_flag {
        multi_tlayer_dependency_map_present_flag = sr.read_flag_or(
            max_mlayer_id.get() > 0,
            "multi_tlayer_dependency_map_present_flag",
            "max_mlayer_id == 0",
            false,
        )?;
        for m_layer in 0..=max_mlayer_id.get() {
            let signaled = m_layer == 0 || multi_tlayer_dependency_map_present_flag;
            sr.in_loop_item("m_layer", usize::from(m_layer), |sr| {
                for curr_tlayer in 1..=max_tlayer_id.get() {
                    sr.in_loop_item("curr_tlayer", usize::from(curr_tlayer), |sr| {
                        if !signaled {
                            return Ok(());
                        }
                        for ref_tlayer in (0..=curr_tlayer).rev() {
                            let bit =
                                sr.in_loop_item("ref_tlayer", usize::from(ref_tlayer), |sr| {
                                    sr.read_flag("tlayer_dependency_map")
                                })?;
                            tlayer_dependency_map.set(m_layer, curr_tlayer, ref_tlayer, bit);
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        if !multi_tlayer_dependency_map_present_flag {
            let max = usize::from(max_mlayer_id.get()).min(MAX_NUM_MLAYERS - 1);
            let first = tlayer_dependency_map.0[0];
            tlayer_dependency_map.0[..=max].fill(first);
        }
    }
    Ok(DependencyMaps {
        mlayer_dependency_present_flag,
        tlayer_dependency_present_flag,
        multi_tlayer_dependency_map_present_flag,
        mlayer_dependency_map,
        tlayer_dependency_map,
    })
}
