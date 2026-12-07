// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Strongly-typed AV2 OBU header identifiers (AV2 v1.0.0 § 5.2, § 6.2.2, Table 6.1).

use serde::{Deserialize, Serialize};

/// `obu_xlayer_id` value (31) denoting global scope (AV2 v1.0.0 § 3, `GLOBAL_XLAYER_ID`).
pub const GLOBAL_XLAYER_ID: ExtendedLayerId = ExtendedLayerId::from_bits(31);

/// `obu_tlayer_id`: temporal layer id of an OBU (2 bits; AV2 § 6.2.2).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TemporalLayerId(u8);

impl TemporalLayerId {
    /// Temporal layer id 0 (the base temporal layer).
    pub const BASE: Self = Self(0);

    /// Creates a temporal layer id from a value already known to fit the 2-bit
    /// `obu_tlayer_id` field (for example, just read from the bitstream).
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Creates a temporal layer id, returning `None` if `value > 3` (2 bits).
    #[must_use]
    pub const fn try_new(value: u8) -> Option<Self> {
        if value <= 3 { Some(Self(value)) } else { None }
    }

    /// Returns the raw value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// `obu_mlayer_id`: embedded layer id of an OBU (3 bits; AV2 § 6.2.2).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct EmbeddedLayerId(u8);

impl EmbeddedLayerId {
    /// Embedded layer id 0 (the base embedded layer).
    pub const BASE: Self = Self(0);

    /// Creates an embedded layer id from a value already known to fit the 3-bit
    /// `obu_mlayer_id` field.
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Creates an embedded layer id, returning `None` if `value > 7` (3 bits).
    #[must_use]
    pub const fn try_new(value: u8) -> Option<Self> {
        if value <= 7 { Some(Self(value)) } else { None }
    }

    /// Returns the raw value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// `obu_xlayer_id`: extended layer id of an OBU (5 bits; AV2 § 6.2.2).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ExtendedLayerId(u8);

impl ExtendedLayerId {
    /// Extended layer id 0 (the base extended layer).
    pub const BASE: Self = Self(0);

    /// Creates an extended layer id from a value already known to fit the 5-bit
    /// `obu_xlayer_id` field.
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Creates an extended layer id, returning `None` if `value > 31` (5 bits).
    #[must_use]
    pub const fn try_new(value: u8) -> Option<Self> {
        if value <= 31 { Some(Self(value)) } else { None }
    }

    /// Returns the raw value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns `true` if this is [`GLOBAL_XLAYER_ID`].
    #[must_use]
    pub const fn is_global(self) -> bool {
        self.0 == GLOBAL_XLAYER_ID.0
    }
}

fn pop_lowest_bit(mask: &mut u32) -> Option<u8> {
    if *mask == 0 {
        return None;
    }
    let bit = mask.trailing_zeros() as u8;
    *mask &= *mask - 1;
    Some(bit)
}

/// Compact 32-bit bitset of [`ExtendedLayerId`] (`0..32`), iterating in ascending id order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XLayerSet(u32);

impl XLayerSet {
    /// Builds a set from a raw 32-bit mask.
    #[must_use]
    pub const fn from_mask(mask: u32) -> Self {
        Self(mask)
    }

    /// Returns the raw 32-bit mask.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` when no layer bit is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Number of extended layers in the set.
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Returns `true` if `id` is present.
    #[must_use]
    pub const fn contains(self, id: ExtendedLayerId) -> bool {
        (self.0 & (1u32 << id.get())) != 0
    }

    /// Inserts `id`, returning `true` if it was not previously set.
    pub const fn insert(&mut self, id: ExtendedLayerId) -> bool {
        let bit = 1u32 << id.get();
        let added = (self.0 & bit) == 0;
        self.0 |= bit;
        added
    }

    /// Clears all bits.
    pub const fn clear(&mut self) {
        self.0 = 0;
    }

    /// Unions `other` into `self`.
    pub const fn union_with(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Iterates present extended layers in ascending id order.
    #[must_use]
    pub const fn iter(self) -> XLayerIter {
        XLayerIter(self.0)
    }
}

/// Ascending iterator over [`XLayerSet`].
#[derive(Debug, Clone)]
pub struct XLayerIter(u32);

impl Iterator for XLayerIter {
    type Item = ExtendedLayerId;

    fn next(&mut self) -> Option<Self::Item> {
        pop_lowest_bit(&mut self.0).map(ExtendedLayerId::from_bits)
    }
}

/// Compact 8-bit bitset of [`EmbeddedLayerId`] (`0..8`), iterating in ascending id order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MLayerSet(u8);

impl MLayerSet {
    /// Builds a set from a raw 8-bit mask.
    #[must_use]
    pub const fn from_mask(mask: u8) -> Self {
        Self(mask)
    }

    /// Returns the raw 8-bit mask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` when no layer bit is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Number of embedded layers in the set.
    #[must_use]
    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Returns `true` if `id` is present.
    #[must_use]
    pub const fn contains(self, id: EmbeddedLayerId) -> bool {
        (self.0 & (1u8 << id.get())) != 0
    }

    /// Inserts `id`, returning `true` if it was not previously set.
    pub const fn insert(&mut self, id: EmbeddedLayerId) -> bool {
        let bit = 1u8 << id.get();
        let added = (self.0 & bit) == 0;
        self.0 |= bit;
        added
    }

    /// Iterates present embedded layers in ascending id order.
    #[must_use]
    pub const fn iter(self) -> MLayerIter {
        MLayerIter(self.0 as u32)
    }
}

/// Ascending iterator over [`MLayerSet`].
#[derive(Debug, Clone)]
pub struct MLayerIter(u32);

impl Iterator for MLayerIter {
    type Item = EmbeddedLayerId;

    fn next(&mut self) -> Option<Self::Item> {
        pop_lowest_bit(&mut self.0).map(EmbeddedLayerId::from_bits)
    }
}

/// AV2 OBU type (`obu_type`; AV2 v1.0.0 Table 6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObuType {
    /// `0` — reserved.
    Reserved0,
    /// `1` — `OBU_SEQUENCE_HEADER`.
    SequenceHeader,
    /// `2` — `OBU_TEMPORAL_DELIMITER`.
    TemporalDelimiter,
    /// `3` — `OBU_MULTI_FRAME_HEADER`.
    MultiFrameHeader,
    /// `4` — `OBU_CLOSED_LOOP_KEY`.
    ClosedLoopKey,
    /// `5` — `OBU_OPEN_LOOP_KEY`.
    OpenLoopKey,
    /// `6` — `OBU_LEADING_TILE_GROUP`.
    LeadingTileGroup,
    /// `7` — `OBU_REGULAR_TILE_GROUP`.
    RegularTileGroup,
    /// `8` — `OBU_METADATA_SHORT`.
    MetadataShort,
    /// `9` — `OBU_METADATA_GROUP`.
    MetadataGroup,
    /// `10` — `OBU_SWITCH`.
    Switch,
    /// `11` — `OBU_LEADING_SEF`.
    LeadingSef,
    /// `12` — `OBU_REGULAR_SEF`.
    RegularSef,
    /// `13` — `OBU_LEADING_TIP`.
    LeadingTip,
    /// `14` — `OBU_REGULAR_TIP`.
    RegularTip,
    /// `15` — `OBU_BUFFER_REMOVAL_TIMING`.
    BufferRemovalTiming,
    /// `16` — `OBU_LAYER_CONFIGURATION_RECORD`.
    LayerConfigurationRecord,
    /// `17` — `OBU_ATLAS_SEGMENT`.
    AtlasSegment,
    /// `18` — `OBU_OPERATING_POINT_SET`.
    OperatingPointSet,
    /// `19` — `OBU_BRIDGE_FRAME`.
    BridgeFrame,
    /// `20` — `OBU_MSDO`.
    Msdo,
    /// `21` — `OBU_RAS_FRAME`.
    RasFrame,
    /// `22` — `OBU_QUANTIZATION_MATRIX`.
    QuantizationMatrix,
    /// `23` — `OBU_FILM_GRAIN`.
    FilmGrain,
    /// `24` — `OBU_CONTENT_INTERPRETATION`.
    ContentInterpretation,
    /// `25` — `OBU_PADDING`.
    Padding,
    /// `26..=31` (and any other raw value) — reserved for future use.
    Reserved(u8),
}

macro_rules! impl_obu_type_table {
    ($(($val:literal, $variant:ident, $name:literal)),+ $(,)?) => {
        impl ObuType {
            /// Maps a raw 5-bit `obu_type` value to an [`ObuType`], preserving reserved values.
            #[must_use]
            #[inline]
            pub const fn from_raw(value: u8) -> Self {
                match value {
                    $($val => Self::$variant,)+
                    other => Self::Reserved(other),
                }
            }

            /// Returns the raw `obu_type` value.
            #[must_use]
            #[inline]
            pub const fn raw(self) -> u8 {
                match self {
                    $(Self::$variant => $val,)+
                    Self::Reserved(value) => value,
                }
            }

            /// Returns the AV2 spec name (e.g. `"OBU_SEQUENCE_HEADER"`; AV2 Table 6.1).
            #[must_use]
            pub const fn spec_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::Reserved(_) => "Reserved",
                }
            }
        }
    };
}

impl_obu_type_table!(
    (0, Reserved0, "Reserved"),
    (1, SequenceHeader, "OBU_SEQUENCE_HEADER"),
    (2, TemporalDelimiter, "OBU_TEMPORAL_DELIMITER"),
    (3, MultiFrameHeader, "OBU_MULTI_FRAME_HEADER"),
    (4, ClosedLoopKey, "OBU_CLOSED_LOOP_KEY"),
    (5, OpenLoopKey, "OBU_OPEN_LOOP_KEY"),
    (6, LeadingTileGroup, "OBU_LEADING_TILE_GROUP"),
    (7, RegularTileGroup, "OBU_REGULAR_TILE_GROUP"),
    (8, MetadataShort, "OBU_METADATA_SHORT"),
    (9, MetadataGroup, "OBU_METADATA_GROUP"),
    (10, Switch, "OBU_SWITCH"),
    (11, LeadingSef, "OBU_LEADING_SEF"),
    (12, RegularSef, "OBU_REGULAR_SEF"),
    (13, LeadingTip, "OBU_LEADING_TIP"),
    (14, RegularTip, "OBU_REGULAR_TIP"),
    (15, BufferRemovalTiming, "OBU_BUFFER_REMOVAL_TIMING"),
    (
        16,
        LayerConfigurationRecord,
        "OBU_LAYER_CONFIGURATION_RECORD"
    ),
    (17, AtlasSegment, "OBU_ATLAS_SEGMENT"),
    (18, OperatingPointSet, "OBU_OPERATING_POINT_SET"),
    (19, BridgeFrame, "OBU_BRIDGE_FRAME"),
    (20, Msdo, "OBU_MSDO"),
    (21, RasFrame, "OBU_RAS_FRAME"),
    (22, QuantizationMatrix, "OBU_QUANTIZATION_MATRIX"),
    (23, FilmGrain, "OBU_FILM_GRAIN"),
    (24, ContentInterpretation, "OBU_CONTENT_INTERPRETATION"),
    (25, Padding, "OBU_PADDING"),
);

impl ObuType {
    /// `true` for reserved OBU types (`0` or `26..=31`); conformant decoders ignore
    /// them (AV2 Table 6.1).
    #[must_use]
    pub const fn is_reserved(self) -> bool {
        matches!(self, Self::Reserved0 | Self::Reserved(_))
    }

    /// `is_tile_group()` per AV2 v1.0.0 § 5.2.1.
    #[must_use]
    pub const fn is_tile_group(self) -> bool {
        matches!(
            self,
            Self::LeadingTileGroup
                | Self::RegularTileGroup
                | Self::ClosedLoopKey
                | Self::OpenLoopKey
                | Self::Switch
                | Self::RasFrame
        )
    }

    /// `is_extensible_obu()` per AV2 v1.0.0 § 5.2.1.
    #[must_use]
    pub const fn is_extensible_obu(self) -> bool {
        matches!(
            self,
            Self::SequenceHeader
                | Self::MultiFrameHeader
                | Self::LayerConfigurationRecord
                | Self::ContentInterpretation
                | Self::OperatingPointSet
                | Self::AtlasSegment
        )
    }

    /// `is_tip_frame()` per AV2 v1.0.0 § 5.2.1.
    #[must_use]
    pub const fn is_tip_frame(self) -> bool {
        matches!(self, Self::LeadingTip | Self::RegularTip)
    }

    /// `is_sef()` (show-existing-frame) per AV2 v1.0.0 § 5.2.1.
    #[must_use]
    pub const fn is_sef(self) -> bool {
        matches!(self, Self::LeadingSef | Self::RegularSef)
    }

    /// `IsRegular` per AV2 v1.0.0 § 5.18.1 (`docs/spec/av2/1.0.0/05-syntax-structures.md`).
    #[must_use]
    #[inline]
    pub const fn is_regular_frame(self) -> bool {
        matches!(
            self,
            Self::OpenLoopKey
                | Self::RegularTileGroup
                | Self::RegularTip
                | Self::RegularSef
                | Self::Switch
                | Self::RasFrame
                | Self::BridgeFrame
        )
    }

    /// `true` for leading frame OBU types (`OBU_LEADING_TILE_GROUP`,
    /// `OBU_LEADING_SEF`, `OBU_LEADING_TIP`; AV2 v1.0.0 § 2, § 7.4.4).
    #[must_use]
    pub const fn is_leading_frame(self) -> bool {
        matches!(
            self,
            Self::LeadingTileGroup | Self::LeadingSef | Self::LeadingTip
        )
    }

    /// `true` if `obu_xlayer_id` must equal [`GLOBAL_XLAYER_ID`] for this type
    /// (AV2 v1.0.0 § 5.2.2 / § 6.2.2: `OBU_MSDO`, `OBU_TEMPORAL_DELIMITER`).
    #[must_use]
    pub const fn requires_global_xlayer(self) -> bool {
        matches!(self, Self::Msdo | Self::TemporalDelimiter)
    }

    /// `true` if this type is permitted to carry `obu_xlayer_id == GLOBAL_XLAYER_ID`
    /// (AV2 v1.0.0 § 6.2.2).
    #[must_use]
    pub const fn permits_global_xlayer(self) -> bool {
        matches!(
            self,
            Self::TemporalDelimiter
                | Self::BufferRemovalTiming
                | Self::MetadataShort
                | Self::MetadataGroup
                | Self::LayerConfigurationRecord
                | Self::AtlasSegment
                | Self::OperatingPointSet
                | Self::Msdo
                | Self::Padding
        )
    }

    /// `true` if both `obu_tlayer_id` and `obu_mlayer_id` must be `0` for this type
    /// (AV2 v1.0.0 § 6.2.2).
    #[must_use]
    pub const fn requires_base_temporal_and_embedded_layer(self) -> bool {
        matches!(
            self,
            Self::SequenceHeader
                | Self::TemporalDelimiter
                | Self::LayerConfigurationRecord
                | Self::OperatingPointSet
                | Self::AtlasSegment
        )
    }

    /// `true` if `obu_tlayer_id` must be `0` for this type (AV2 v1.0.0 § 6.2.2:
    /// `OBU_CLOSED_LOOP_KEY`, `OBU_OPEN_LOOP_KEY`, `OBU_SWITCH`, `OBU_RAS_FRAME`).
    #[must_use]
    pub const fn requires_base_temporal_layer(self) -> bool {
        matches!(
            self,
            Self::ClosedLoopKey | Self::OpenLoopKey | Self::Switch | Self::RasFrame
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_round_trips_for_all_values() {
        for raw in 0u8..=31 {
            assert_eq!(ObuType::from_raw(raw).raw(), raw);
        }
    }

    #[test]
    fn reserved_values() {
        assert_eq!(ObuType::from_raw(0), ObuType::Reserved0);
        assert_eq!(ObuType::from_raw(26), ObuType::Reserved(26));
        assert!(ObuType::from_raw(31).is_reserved());
        assert!(!ObuType::SequenceHeader.is_reserved());
    }

    #[test]
    fn global_xlayer_constant() {
        assert_eq!(GLOBAL_XLAYER_ID.get(), 31);
        assert!(GLOBAL_XLAYER_ID.is_global());
        assert!(!ExtendedLayerId::from_bits(0).is_global());
    }

    #[test]
    fn checked_constructors_enforce_field_widths() {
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
    }

    #[test]
    fn helper_predicates_match_spec() {
        assert!(ObuType::Msdo.requires_global_xlayer());
        assert!(ObuType::TemporalDelimiter.requires_global_xlayer());
        assert!(!ObuType::SequenceHeader.requires_global_xlayer());

        assert!(ObuType::RegularTileGroup.is_tile_group());
        assert!(ObuType::Switch.is_tile_group());
        assert!(!ObuType::SequenceHeader.is_tile_group());

        assert!(ObuType::SequenceHeader.is_extensible_obu());
        assert!(ObuType::AtlasSegment.is_extensible_obu());
        assert!(!ObuType::TemporalDelimiter.is_extensible_obu());

        assert!(ObuType::AtlasSegment.requires_base_temporal_and_embedded_layer());
        assert!(ObuType::ClosedLoopKey.requires_base_temporal_layer());
        assert!(ObuType::Padding.permits_global_xlayer());
        assert!(!ObuType::SequenceHeader.permits_global_xlayer());
    }
}
