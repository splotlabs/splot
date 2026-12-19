// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Strongly-typed AV2 OBU header identifiers (AV2 v1.0.0 § 5.2, § 6.2.2, Table 6.1).

use serde::{Deserialize, Serialize};
/// `obu_xlayer_id` value (31) denoting global scope (AV2 § 3, `GLOBAL_XLAYER_ID`).
pub const GLOBAL_XLAYER_ID: ExtendedLayerId = ExtendedLayerId::from_bits(31);
macro_rules! define_layer_ids {
    ($($(#[$meta:meta])* $name:ident, max = $max:literal;)+) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
            pub struct $name(u8);
            impl $name {
                /// Base layer id (`0`).
                pub const BASE: Self = Self(0);
                /// Creates an id from a bit-width-checked value.
                pub const fn from_bits(value: u8) -> Self { Self(value) }
                /// Creates an id if `value <= max`.
                pub const fn try_new(value: u8) -> Option<Self> {
                    if value <= $max { Some(Self(value)) } else { None }
                }
                /// Returns the raw value.
                pub const fn get(self) -> u8 { self.0 }
            }
        )+
    };
}
define_layer_ids! {
    /// `obu_tlayer_id`: temporal layer id (2 bits; AV2 § 6.2.2).
    TemporalLayerId, max = 3;
    /// `obu_mlayer_id`: embedded layer id (3 bits; AV2 § 6.2.2).
    EmbeddedLayerId, max = 7;
    /// `obu_xlayer_id`: extended layer id (5 bits; AV2 § 6.2.2).
    ExtendedLayerId, max = 31;
}
impl ExtendedLayerId {
    /// Returns `true` if this is [`GLOBAL_XLAYER_ID`].
    pub const fn is_global(self) -> bool {
        self.0 == GLOBAL_XLAYER_ID.0
    }
}
macro_rules! define_layer_sets {
    ($($(#[$meta:meta])* $set:ident($raw:ty), iter = $iter:ident, item = $item:ident, limit = $limit:literal;)+) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
            pub struct $set($raw);
            impl $set {
                /// Builds a set from a raw bitmask.
                pub const fn from_mask(mask: $raw) -> Self { Self(mask) }
                /// Returns the raw bitmask.
                pub const fn bits(self) -> $raw { self.0 }
                /// Returns `true` when empty.
                pub const fn is_empty(self) -> bool { self.0 == 0 }
                /// Number of layers in the set.
                pub const fn len(self) -> usize { self.0.count_ones() as usize }
                const fn bit(id: $item) -> $raw {
                    const ONE: $raw = 1;
                    let raw = id.get();
                    if raw < $limit { ONE << raw } else { 0 }
                }
                /// Returns `true` if `id` is present.
                pub const fn contains(self, id: $item) -> bool { (self.0 & Self::bit(id)) != 0 }
                /// Inserts `id`, returning `true` if newly added.
                pub const fn insert(&mut self, id: $item) -> bool {
                    let prev = self.0;
                    self.0 |= Self::bit(id);
                    self.0 != prev
                }
                /// Iterates present layers in ascending order.
                pub const fn iter(self) -> $iter { $iter(self.0) }
            }
            #[doc = concat!("Ascending iterator over [`", stringify!($set), "`].")]
            #[derive(Debug, Clone)]
            pub struct $iter($raw);
            impl Iterator for $iter {
                type Item = $item;
                fn next(&mut self) -> Option<Self::Item> {
                    if self.0 == 0 { return None; }
                    let bit = self.0.trailing_zeros() as u8;
                    self.0 &= self.0 - 1;
                    Some($item::from_bits(bit))
                }
            }
        )+
    };
}
define_layer_sets! {
    /// Compact 32-bit bitset of [`ExtendedLayerId`] (`0..32`).
    XLayerSet(u32), iter = XLayerIter, item = ExtendedLayerId, limit = 32;
    /// Compact 8-bit bitset of [`EmbeddedLayerId`] (`0..8`).
    MLayerSet(u8), iter = MLayerIter, item = EmbeddedLayerId, limit = 8;
}
impl XLayerSet {
    /// Clears all bits.
    pub const fn clear(&mut self) {
        self.0 = 0;
    }
    /// Unions `other` into `self`.
    pub const fn union_with(&mut self, other: Self) {
        self.0 |= other.0;
    }
}
macro_rules! define_obu_types {
    ($(($val:literal, $variant:ident, $name:literal)),+ $(,)?) => {
        /// AV2 OBU type (`obu_type`; AV2 v1.0.0 Table 6.1).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum ObuType {
            $(#[doc = concat!("`", stringify!($val), "` — `", $name, "`.")] $variant,)+
            /// `26..=31` (or other raw value) — reserved.
            Reserved(u8),
        }
        impl ObuType {
            /// Maps a raw 5-bit `obu_type` value to an [`ObuType`].
            #[inline]
            pub const fn from_raw(value: u8) -> Self {
                match value { $($val => Self::$variant,)+ other => Self::Reserved(other) }
            }
            /// Returns the raw `obu_type` value.
            #[inline]
            pub const fn raw(self) -> u8 {
                match self { $(Self::$variant => $val,)+ Self::Reserved(v) => v }
            }
            /// Returns the AV2 Table 6.1 spec name.
            pub const fn spec_name(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ Self::Reserved(_) => "Reserved" }
            }
        }
    };
}
define_obu_types! {
    (0, Reserved0, "Reserved"), (1, SequenceHeader, "OBU_SEQUENCE_HEADER"),
    (2, TemporalDelimiter, "OBU_TEMPORAL_DELIMITER"), (3, MultiFrameHeader, "OBU_MULTI_FRAME_HEADER"),
    (4, ClosedLoopKey, "OBU_CLOSED_LOOP_KEY"), (5, OpenLoopKey, "OBU_OPEN_LOOP_KEY"),
    (6, LeadingTileGroup, "OBU_LEADING_TILE_GROUP"), (7, RegularTileGroup, "OBU_REGULAR_TILE_GROUP"),
    (8, MetadataShort, "OBU_METADATA_SHORT"), (9, MetadataGroup, "OBU_METADATA_GROUP"),
    (10, Switch, "OBU_SWITCH"), (11, LeadingSef, "OBU_LEADING_SEF"),
    (12, RegularSef, "OBU_REGULAR_SEF"), (13, LeadingTip, "OBU_LEADING_TIP"),
    (14, RegularTip, "OBU_REGULAR_TIP"), (15, BufferRemovalTiming, "OBU_BUFFER_REMOVAL_TIMING"),
    (16, LayerConfigurationRecord, "OBU_LAYER_CONFIGURATION_RECORD"), (17, AtlasSegment, "OBU_ATLAS_SEGMENT"),
    (18, OperatingPointSet, "OBU_OPERATING_POINT_SET"), (19, BridgeFrame, "OBU_BRIDGE_FRAME"),
    (20, Msdo, "OBU_MSDO"), (21, RasFrame, "OBU_RAS_FRAME"),
    (22, QuantizationMatrix, "OBU_QUANTIZATION_MATRIX"), (23, FilmGrain, "OBU_FILM_GRAIN"),
    (24, ContentInterpretation, "OBU_CONTENT_INTERPRETATION"), (25, Padding, "OBU_PADDING"),
}
macro_rules! obu_predicates {
    ($($(#[$meta:meta])* $fn:ident => $($pat:pat_param)|+,)+) => {
        impl ObuType {
            $(
                $(#[$meta])*
                pub const fn $fn(self) -> bool { matches!(self, $($pat)|+) }
            )+
        }
    };
}
obu_predicates! {
    /// `true` for reserved OBU types (`0` or `26..=31`).
    is_reserved => Self::Reserved0 | Self::Reserved(_),
    /// `is_tile_group()` (AV2 § 5.2.1).
    is_tile_group => Self::LeadingTileGroup | Self::RegularTileGroup | Self::ClosedLoopKey | Self::OpenLoopKey | Self::Switch | Self::RasFrame,
    /// `is_extensible_obu()` (AV2 § 5.2.1).
    is_extensible_obu => Self::SequenceHeader | Self::MultiFrameHeader | Self::LayerConfigurationRecord | Self::ContentInterpretation | Self::OperatingPointSet | Self::AtlasSegment,
    /// `is_tip_frame()` (AV2 § 5.2.1).
    is_tip_frame => Self::LeadingTip | Self::RegularTip,
    /// `is_sef()` (AV2 § 5.2.1).
    is_sef => Self::LeadingSef | Self::RegularSef,
    /// `true` if the OBU carries coded frame data or a frame header (AV2 § 5.2.1).
    is_frame_bearing => Self::LeadingTileGroup | Self::RegularTileGroup | Self::ClosedLoopKey | Self::OpenLoopKey | Self::Switch | Self::RasFrame | Self::LeadingTip | Self::RegularTip | Self::LeadingSef | Self::RegularSef | Self::BridgeFrame,
    /// `IsRegular` (AV2 § 5.18.1).
    #[inline]
    is_regular_frame => Self::OpenLoopKey | Self::RegularTileGroup | Self::RegularTip | Self::RegularSef | Self::Switch | Self::RasFrame | Self::BridgeFrame,
    /// `true` for leading frame OBU types (AV2 § 2, § 7.4.4).
    is_leading_frame => Self::LeadingTileGroup | Self::LeadingSef | Self::LeadingTip,
    /// `true` if `obu_xlayer_id` must equal [`GLOBAL_XLAYER_ID`] (§ 5.2.2 / § 6.2.2).
    requires_global_xlayer => Self::Msdo | Self::TemporalDelimiter,
    /// `true` if `obu_xlayer_id == GLOBAL_XLAYER_ID` is permitted (§ 6.2.2).
    permits_global_xlayer => Self::TemporalDelimiter | Self::BufferRemovalTiming | Self::MetadataShort | Self::MetadataGroup | Self::LayerConfigurationRecord | Self::AtlasSegment | Self::OperatingPointSet | Self::Msdo | Self::Padding,
    /// `true` if both `obu_tlayer_id` and `obu_mlayer_id` must be `0` (§ 6.2.2).
    requires_base_temporal_and_embedded_layer => Self::SequenceHeader | Self::TemporalDelimiter | Self::LayerConfigurationRecord | Self::OperatingPointSet | Self::AtlasSegment,
    /// `true` if `obu_tlayer_id` must be `0` (§ 6.2.2).
    requires_base_temporal_layer => Self::ClosedLoopKey | Self::OpenLoopKey | Self::Switch | Self::RasFrame,
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layer_ids_and_obu_types_match_spec() {
        for raw in 0u8..=31 {
            assert_eq!(ObuType::from_raw(raw).raw(), raw);
        }
        assert_eq!(
            (ObuType::from_raw(0), ObuType::from_raw(26)),
            (ObuType::Reserved0, ObuType::Reserved(26))
        );
        assert!(ObuType::from_raw(31).is_reserved() && !ObuType::SequenceHeader.is_reserved());
        assert!(
            GLOBAL_XLAYER_ID.get() == 31
                && GLOBAL_XLAYER_ID.is_global()
                && !ExtendedLayerId::from_bits(0).is_global()
        );
        assert_eq!(
            TemporalLayerId::try_new(3).map(TemporalLayerId::get),
            Some(3)
        );
        assert!(TemporalLayerId::try_new(4).is_none());
        assert_eq!(
            EmbeddedLayerId::try_new(7).map(EmbeddedLayerId::get),
            Some(7)
        );
        assert!(EmbeddedLayerId::try_new(8).is_none());
        assert_eq!(
            ExtendedLayerId::try_new(31).map(ExtendedLayerId::get),
            Some(31)
        );
        assert!(ExtendedLayerId::try_new(32).is_none());
        assert!(
            ObuType::Msdo.requires_global_xlayer()
                && ObuType::TemporalDelimiter.requires_global_xlayer()
                && !ObuType::SequenceHeader.requires_global_xlayer()
        );
        assert!(
            ObuType::RegularTileGroup.is_tile_group()
                && ObuType::Switch.is_tile_group()
                && !ObuType::SequenceHeader.is_tile_group()
        );
        assert!(
            ObuType::SequenceHeader.is_extensible_obu()
                && ObuType::AtlasSegment.is_extensible_obu()
                && !ObuType::TemporalDelimiter.is_extensible_obu()
        );
        assert!(
            ObuType::AtlasSegment.requires_base_temporal_and_embedded_layer()
                && ObuType::ClosedLoopKey.requires_base_temporal_layer()
        );
        assert!(
            ObuType::Padding.permits_global_xlayer()
                && !ObuType::SequenceHeader.permits_global_xlayer()
        );
    }
}
