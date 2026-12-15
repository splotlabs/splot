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
        let max_mlayer = usize::from(max_mlayer_id.get()).min(MAX_NUM_MLAYERS - 1);
        let mut map = [0u8; MAX_NUM_MLAYERS];
        for (curr, row) in map.iter_mut().enumerate().take(max_mlayer + 1) {
            *row = ((1u16 << (curr + 1)) - 1) as u8;
        }
        Self(map)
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
    pub fn presence_map(&self) -> MLayerPresenceMap {
        let mut presence = [0u8; MAX_NUM_MLAYERS];
        for mlayer_id in 0..MAX_NUM_MLAYERS {
            let deps = self.0[mlayer_id] | (1u8 << mlayer_id);
            let mut row = 0u8;
            for ref_mlayer in 0..MAX_NUM_MLAYERS {
                let bit = 1u8 << ref_mlayer;
                if deps & bit != 0 {
                    row |= bit;
                    let inherited = if ref_mlayer == mlayer_id {
                        row
                    } else {
                        presence[ref_mlayer]
                    };
                    row |= inherited & (bit - 1);
                }
            }
            presence[mlayer_id] = row;
        }
        MLayerPresenceMap(presence)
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
    pub fn default_for(max_tlayer_id: TemporalLayerId, max_mlayer_id: EmbeddedLayerId) -> Self {
        let max_t = usize::from(max_tlayer_id.get()).min(MAX_NUM_TLAYERS - 1);
        let max_m = usize::from(max_mlayer_id.get()).min(MAX_NUM_MLAYERS - 1);
        let mut plane = 0u16;
        for t in 0..=max_t {
            plane |= ((1u16 << (t + 1)) - 1) << (t * MAX_NUM_TLAYERS);
        }
        let mut map = [0u16; MAX_NUM_MLAYERS];
        map[..=max_m].fill(plane);
        Self(map)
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
            sr.in_loop_item("m_layer", usize::from(m_layer), |sr| {
                for curr_tlayer in 1..=max_tlayer_id.get() {
                    sr.in_loop_item("curr_tlayer", usize::from(curr_tlayer), |sr| {
                        for ref_tlayer in (0..=curr_tlayer).rev() {
                            let bit = if multi_tlayer_dependency_map_present_flag || m_layer == 0 {
                                sr.in_loop_item("ref_tlayer", usize::from(ref_tlayer), |sr| {
                                    sr.read_flag("tlayer_dependency_map")
                                })?
                            } else {
                                tlayer_dependency_map.depends_on(
                                    EmbeddedLayerId::from_bits(0),
                                    TemporalLayerId::from_bits(curr_tlayer),
                                    TemporalLayerId::from_bits(ref_tlayer),
                                )
                            };
                            tlayer_dependency_map.set(m_layer, curr_tlayer, ref_tlayer, bit);
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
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
