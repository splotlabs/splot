// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header syntax model (AV2 v1.0.0 § 5.4).

use crate::bitio::BitReader;
use crate::error::{Error, Result, SequenceHeaderErrorKind};
use crate::headers::frame::ceil_log2;
use crate::span::{BitOffset, ByteOffset};
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};
use crate::tile::TileParamsInput;
use crate::types::{EmbeddedLayerId, TemporalLayerId};

mod child_configs;
mod layer_dependency;
mod profile;

pub use child_configs::{
    CdefOnSkipTxfm, DrlReorder, MAX_REF_FRAMES, SequenceFilterConfig, SequenceInterConfig,
    SequenceIntraConfig, SequencePartitionConfig, SequenceSccConfig, SequenceSegmentConfig,
    SequenceTileConfig, SequenceTqEntropyConfig, SuperblockSize, parse_sequence_filter_config,
    parse_sequence_inter_config, parse_sequence_intra_config, parse_sequence_partition_config,
    parse_sequence_scc_config, parse_sequence_segment_config, parse_sequence_tile_config,
    parse_sequence_transform_quant_entropy_config,
};
pub use layer_dependency::{
    MAX_NUM_MLAYERS, MAX_NUM_TLAYERS, MLayerDependencyMap, MLayerPresenceMap, TLayerDependencyMap,
};
pub use profile::ProfileIdc;

/// `MAX_SEQ_NUM` for `seq_header_id` validation (AV2 v1.0.0 § 6.4.1).
pub const MAX_SEQ_NUM: u32 = 16;

/// `seq_header_id` (AV2 v1.0.0 § 5.4.1 / § 6.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SequenceHeaderId(u8);

impl SequenceHeaderId {
    /// Sequence header id `0`.
    pub const ZERO: Self = Self(0);

    /// Creates a sequence-header id if `value < MAX_SEQ_NUM`.
    #[must_use]
    pub const fn try_new(value: u32) -> Option<Self> {
        if value < MAX_SEQ_NUM {
            Some(Self(value as u8))
        } else {
            None
        }
    }

    /// Returns the raw `seq_header_id` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// `seq_level_idx` (AV2 v1.0.0 § 5.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LevelIdx(u8);

impl LevelIdx {
    /// Creates a level index from the 5-bit `seq_level_idx` field.
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Returns the raw `seq_level_idx` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns `true` when a sequence header with this level and `single_picture_header_flag` codes `seq_tier` (§ 5.4.1); otherwise `seq_tier` is 0.
    #[must_use]
    pub const fn codes_tier(self, single_picture_header_flag: bool) -> bool {
        self.0 > 3 && !single_picture_header_flag
    }
}

/// `seq_tier` (AV2 v1.0.0 § 5.4.1 / § 6.4.1). `Default` is the main tier,
/// the value of an absent `seq_tier`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    /// Main tier (`seq_tier == 0`).
    #[default]
    Main,
    /// High tier (`seq_tier == 1`).
    High,
}

impl Tier {
    /// Creates a tier from the 1-bit `seq_tier` field.
    #[must_use]
    pub const fn from_bit(bit: u8) -> Self {
        if bit == 0 { Self::Main } else { Self::High }
    }
}

/// `chroma_format_idc` values from AV2 Table 6.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChromaFormatIdc {
    /// `CHROMA_FORMAT_420`.
    Yuv420,
    /// `CHROMA_FORMAT_400`.
    Monochrome,
    /// `CHROMA_FORMAT_444`.
    Yuv444,
    /// `CHROMA_FORMAT_422`.
    Yuv422,
}

impl ChromaFormatIdc {
    /// Creates a chroma format from `chroma_format_idc`.
    #[must_use]
    pub const fn try_new(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Yuv420),
            1 => Some(Self::Monochrome),
            2 => Some(Self::Yuv444),
            3 => Some(Self::Yuv422),
            _ => None,
        }
    }

    /// Returns the raw `chroma_format_idc` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        match self {
            Self::Yuv420 => 0,
            Self::Monochrome => 1,
            Self::Yuv444 => 2,
            Self::Yuv422 => 3,
        }
    }

    /// Returns `true` for `CHROMA_FORMAT_400`.
    #[must_use]
    pub const fn is_monochrome(self) -> bool {
        matches!(self, Self::Monochrome)
    }

    /// Returns `(SubsamplingX, SubsamplingY)` (§ 6.4.1): monochrome streams derive the
    /// 4:2:0 values.
    #[inline]
    #[must_use]
    pub const fn subsampling(self) -> (bool, bool) {
        match self {
            Self::Yuv420 | Self::Monochrome => (true, true),
            Self::Yuv422 => (true, false),
            Self::Yuv444 => (false, false),
        }
    }
}

/// `bit_depth_idc` values from AV2 Table 6.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BitDepthIdc {
    /// 10-bit samples (`bit_depth_idc == 0`).
    Ten,
    /// 8-bit samples (`bit_depth_idc == 1`).
    Eight,
}

impl BitDepthIdc {
    /// Creates a bit-depth id from `bit_depth_idc`.
    #[must_use]
    pub const fn try_new(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Ten),
            1 => Some(Self::Eight),
            _ => None,
        }
    }

    /// Returns the raw `bit_depth_idc` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        match self {
            Self::Ten => 0,
            Self::Eight => 1,
        }
    }

    /// Returns the sample bit depth derived by AV2 Table 6.3.
    #[must_use]
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Ten => 10,
            Self::Eight => 8,
        }
    }
}

/// `seq_lcr_id` (AV2 v1.0.0 § 5.4.1). `Default` is `0` (no LCR).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LcrId(u8);

impl LcrId {
    /// Creates an LCR id from the 3-bit `seq_lcr_id` field.
    #[must_use]
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }

    /// Returns the raw `seq_lcr_id` value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Number of bits used for a frame dimension syntax element (AV2 § 5.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameDimensionBits(u8);

impl FrameDimensionBits {
    /// Creates the bit count from `frame_*_bits_minus_1`.
    #[must_use]
    pub const fn from_minus_1(value: u8) -> Self {
        Self(value + 1)
    }

    /// Returns the number of bits.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Maximum frame width derived from `max_frame_width_minus_1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameWidth(u32);

impl FrameWidth {
    /// Creates a frame width from `max_frame_width_minus_1`.
    #[must_use]
    pub const fn from_minus_1(value: u32) -> Self {
        Self(value + 1)
    }

    /// Returns the frame width in pixels.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Returns `max_frame_width_minus_1`.
    #[must_use]
    pub const fn minus_1(self) -> u32 {
        self.0 - 1
    }
}

/// Maximum frame height derived from `max_frame_height_minus_1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameHeight(u32);

impl FrameHeight {
    /// Creates a frame height from `max_frame_height_minus_1`.
    #[must_use]
    pub const fn from_minus_1(value: u32) -> Self {
        Self(value + 1)
    }

    /// Returns the frame height in pixels.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Returns `max_frame_height_minus_1`.
    #[must_use]
    pub const fn minus_1(self) -> u32 {
        self.0 - 1
    }
}

/// Cropping window offsets of a sequence header (AV2 v1.0.0 § 5.4.1 / § 6.4.1)
/// or of an `lcr_rep_info()` (`lcr_cropping_win_*_offset`, § 5.8.7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CroppingWindow {
    /// `seq_cropping_win_left_offset`.
    pub left: u32,
    /// `seq_cropping_win_right_offset`.
    pub right: u32,
    /// `seq_cropping_win_top_offset`.
    pub top: u32,
    /// `seq_cropping_win_bottom_offset`.
    pub bottom: u32,
}

impl CroppingWindow {
    /// Whether the window fits a `width x height` maximum frame of `chroma` that every frame codes at that size: each offset is at most the dimension minus 1 (§ 6.4.1), `CropWidth` and `CropHeight` are above 0, and with chroma `CropLeft` and `CropTop` fall on a chroma sample (§ 6.17.4.4).
    #[must_use]
    pub fn fits(&self, width: u32, height: u32, chroma: ChromaFormatIdc) -> bool {
        let (sub_x, sub_y) = match chroma {
            ChromaFormatIdc::Yuv420 => (1, 1),
            ChromaFormatIdc::Yuv422 => (1, 0),
            ChromaFormatIdc::Yuv444 | ChromaFormatIdc::Monochrome => (0, 0),
        };
        let fits = |a: u32, b: u32, size: u32, sub: u32| {
            a < size
                && b < size
                && u64::from(a) + u64::from(b) < u64::from(size)
                && a.trailing_zeros() >= sub
        };
        fits(self.left, self.right, width, sub_x) && fits(self.top, self.bottom, height, sub_y)
    }
}

/// `SeqMaxMlayerCnt`, derived from `seq_max_mlayer_cnt_minus_1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EmbeddedLayerCount(u8);

impl EmbeddedLayerCount {
    /// Creates a count if `seq_max_mlayer_cnt_minus_1 <= max_mlayer_id`.
    #[must_use]
    pub const fn try_from_minus_1(minus_1: u32, max_mlayer_id: EmbeddedLayerId) -> Option<Self> {
        if minus_1 <= max_mlayer_id.get() as u32 {
            Some(Self((minus_1 + 1) as u8))
        } else {
            None
        }
    }

    /// Creates a count for the inferred single-layer case.
    #[must_use]
    pub const fn one() -> Self {
        Self(1)
    }

    /// Returns the embedded-layer count.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Parsed general sequence-header fields through AV2 § 5.4.1 dependency maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SequenceHeaderGeneral {
    /// `seq_header_id`.
    pub seq_header_id: SequenceHeaderId,
    /// `seq_profile_idc`.
    pub seq_profile_idc: ProfileIdc,
    /// `single_picture_header_flag`.
    pub single_picture_header_flag: bool,
    /// `seq_level_idx`.
    pub seq_level_idx: LevelIdx,
    /// `seq_tier`.
    pub seq_tier: Tier,
    /// `chroma_format_idc`.
    pub chroma_format_idc: ChromaFormatIdc,
    /// `bit_depth_idc`.
    pub bit_depth_idc: BitDepthIdc,
    /// `seq_lcr_id`.
    pub seq_lcr_id: LcrId,
    /// `still_picture`.
    pub still_picture: bool,
    /// `max_tlayer_id`.
    pub max_tlayer_id: TemporalLayerId,
    /// `max_mlayer_id`.
    pub max_mlayer_id: EmbeddedLayerId,
    /// `SeqMaxMlayerCnt`.
    pub seq_max_mlayer_count: EmbeddedLayerCount,
    /// `monotonic_output_order_flag`.
    pub monotonic_output_order_flag: bool,
    /// `frame_width_bits_minus_1 + 1`.
    pub frame_width_bits: FrameDimensionBits,
    /// `frame_height_bits_minus_1 + 1`.
    pub frame_height_bits: FrameDimensionBits,
    /// `max_frame_width_minus_1 + 1`.
    pub max_frame_width: FrameWidth,
    /// `max_frame_height_minus_1 + 1`.
    pub max_frame_height: FrameHeight,
    /// `seq_cropping_window_present_flag` (`f(1)`); retained so the § 6.8.8 `lcr_cropping_window_present_flag == seq_cropping_window_present_flag` equality can be checked exactly (a `false` flag infers all-zero offsets, otherwise indistinguishable from a present all-zero window).
    pub seq_cropping_window_present_flag: bool,
    /// Cropping offsets inferred or parsed from the sequence header.
    pub cropping_window: CroppingWindow,
    /// `seq_initial_display_delay_minus_1`, if present.
    pub seq_initial_display_delay_minus_1: Option<u8>,
    /// `decoder_model_info_present_flag`.
    pub decoder_model_info_present_flag: bool,
    /// `num_units_in_decoding_tick`, if decoder model information is present.
    pub num_units_in_decoding_tick: Option<u32>,
    /// `seq_decoder_model_info_present_flag`.
    pub seq_decoder_model_info_present_flag: bool,
    /// Parsed `seq_decoder_model_info()` (§ 5.4.13), present when signalled.
    pub decoder_model_info: Option<SequenceDecoderModelInfo>,
    /// `mlayer_dependency_present_flag` (`f(1)`), read only when
    /// `max_mlayer_id > 0` and inferred `0` otherwise (AV2 § 5.4.1).
    pub mlayer_dependency_present_flag: bool,
    /// `tlayer_dependency_present_flag` (`f(1)`), read only when
    /// `max_tlayer_id > 0` and inferred `0` otherwise (AV2 § 5.4.1).
    pub tlayer_dependency_present_flag: bool,
    /// `multi_tlayer_dependency_map_present_flag` (`f(1)`), read only when `tlayer_dependency_present_flag` is set and `max_mlayer_id > 0`; inferred `0` otherwise (AV2 § 5.4.1).
    pub multi_tlayer_dependency_map_present_flag: bool,
    /// Derived `MLayerDependencyMap` (AV2 § 5.4.1 default fill plus signaled
    /// overrides).
    pub mlayer_dependency_map: MLayerDependencyMap,
    /// Derived `TLayerDependencyMap` (AV2 § 5.4.1 default fill plus signaled overrides, with embedded-layer-0 row replication when `multi_tlayer_dependency_map_present_flag == 0`).
    pub tlayer_dependency_map: TLayerDependencyMap,
}

/// Parses the general sequence-header syntax through dependency maps (AV2 § 5.4.1).
///
/// # Errors
/// Returns typed [`Error`] values for EOF, malformed descriptors, or local § 6.4.1 conformance violations.
pub fn parse_sequence_header_general(reader: &mut BitReader<'_>) -> Result<SequenceHeaderGeneral> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_sequence_header_general_with_reader(&mut sr)
}

/// Parses the general `sequence_header_obu()` fields (AV2 v1.0.0 § 5.4.1) while
/// reporting syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns typed [`Error`] values for EOF, malformed descriptors, or local § 6.4.1 conformance violations.
pub fn parse_sequence_header_general_observed(
    reader: &mut BitReader<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<SequenceHeaderGeneral> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_sequence_header_general_with_reader(&mut sr)
}

pub(crate) fn parse_sequence_header_general_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceHeaderGeneral> {
    let seq_header_id_start = sr.rel_bit();
    let seq_header_id_offset = sr.byte_offset();
    let seq_header_id_bit_offset = sr.bit_offset();
    let seq_header_id_raw = sr.read_uvlc("seq_header_id")?;
    let Some(seq_header_id) = SequenceHeaderId::try_new(seq_header_id_raw) else {
        return sr.fail(
            seq_header_id_start,
            Some("seq_header_id"),
            invalid_sequence_header(
                seq_header_id_offset,
                seq_header_id_bit_offset,
                SequenceHeaderErrorKind::SeqHeaderIdOutOfRange,
            ),
        );
    };

    let seq_profile_idc = ProfileIdc::from_bits(sr.read_bits_u8("seq_profile_idc", 5)?);
    let single_picture_header_flag = sr.read_flag("single_picture_header_flag")?;
    let seq_level_idx = LevelIdx::from_bits(sr.read_bits_u8("seq_level_idx", 5)?);
    let seq_tier = if seq_level_idx.codes_tier(single_picture_header_flag) {
        Tier::from_bit(sr.read_bit("seq_tier")?)
    } else {
        sr.inferred_u64(
            "seq_tier",
            "!(seq_level_idx > 3 && !single_picture_header_flag)",
            0,
        );
        Tier::Main
    };

    let chroma_start = sr.rel_bit();
    let chroma_offset = sr.byte_offset();
    let chroma_bit_offset = sr.bit_offset();
    let chroma_raw = sr.read_uvlc("chroma_format_idc")?;
    let Some(chroma_format_idc) = ChromaFormatIdc::try_new(chroma_raw) else {
        return sr.fail(
            chroma_start,
            Some("chroma_format_idc"),
            invalid_sequence_header(
                chroma_offset,
                chroma_bit_offset,
                SequenceHeaderErrorKind::ChromaFormatOutOfRange,
            ),
        );
    };

    let bit_depth_start = sr.rel_bit();
    let bit_depth_offset = sr.byte_offset();
    let bit_depth_bit_offset = sr.bit_offset();
    let bit_depth_raw = sr.read_uvlc("bit_depth_idc")?;
    let Some(bit_depth_idc) = BitDepthIdc::try_new(bit_depth_raw) else {
        return sr.fail(
            bit_depth_start,
            Some("bit_depth_idc"),
            invalid_sequence_header(
                bit_depth_offset,
                bit_depth_bit_offset,
                SequenceHeaderErrorKind::BitDepthOutOfRange,
            ),
        );
    };

    let (
        seq_lcr_id,
        still_picture,
        max_tlayer_id,
        max_mlayer_id,
        seq_max_mlayer_count,
        monotonic_output_order_flag,
    ) = if single_picture_header_flag {
        sr.inferred_u64("seq_lcr_id", "single_picture_header_flag", 0);
        sr.inferred_bool("still_picture", "single_picture_header_flag", true);
        sr.inferred_u64("max_tlayer_id", "single_picture_header_flag", 0);
        sr.inferred_u64("max_mlayer_id", "single_picture_header_flag", 0);
        sr.inferred_u64(
            "seq_max_mlayer_cnt_minus_1",
            "single_picture_header_flag",
            0,
        );
        sr.inferred_bool(
            "monotonic_output_order_flag",
            "single_picture_header_flag",
            true,
        );
        (
            LcrId::from_bits(0),
            true,
            TemporalLayerId::from_bits(0),
            EmbeddedLayerId::from_bits(0),
            EmbeddedLayerCount::one(),
            true,
        )
    } else {
        let seq_lcr_id = LcrId::from_bits(sr.read_bits_u8("seq_lcr_id", 3)?);
        let still_picture = sr.read_flag("still_picture")?;
        let max_tlayer_id = TemporalLayerId::from_bits(sr.read_bits_u8("max_tlayer_id", 2)?);
        let max_mlayer_id = EmbeddedLayerId::from_bits(sr.read_bits_u8("max_mlayer_id", 3)?);
        let seq_max_mlayer_count = if max_mlayer_id.get() > 0 {
            let n = ceil_log2(u32::from(max_mlayer_id.get()) + 1);
            let count_start = sr.rel_bit();
            let count_offset = sr.byte_offset();
            let count_bit_offset = sr.bit_offset();
            let seq_max_mlayer_cnt_minus_1 = sr.read_bits("seq_max_mlayer_cnt_minus_1", n)?;
            let Some(count) =
                EmbeddedLayerCount::try_from_minus_1(seq_max_mlayer_cnt_minus_1, max_mlayer_id)
            else {
                return sr.fail(
                    count_start,
                    Some("seq_max_mlayer_cnt_minus_1"),
                    invalid_sequence_header(
                        count_offset,
                        count_bit_offset,
                        SequenceHeaderErrorKind::SeqMaxMlayerCountOutOfRange,
                    ),
                );
            };
            count
        } else {
            sr.inferred_u64("seq_max_mlayer_cnt_minus_1", "max_mlayer_id == 0", 0);
            EmbeddedLayerCount::one()
        };
        let monotonic_output_order_flag = sr.read_flag("monotonic_output_order_flag")?;
        (
            seq_lcr_id,
            still_picture,
            max_tlayer_id,
            max_mlayer_id,
            seq_max_mlayer_count,
            monotonic_output_order_flag,
        )
    };

    let frame_width_bits =
        FrameDimensionBits::from_minus_1(sr.read_bits_u8("frame_width_bits_minus_1", 4)?);
    let frame_height_bits =
        FrameDimensionBits::from_minus_1(sr.read_bits_u8("frame_height_bits_minus_1", 4)?);
    let max_frame_width_minus_1 =
        sr.read_bits("max_frame_width_minus_1", u32::from(frame_width_bits.get()))?;
    let max_frame_height_minus_1 = sr.read_bits(
        "max_frame_height_minus_1",
        u32::from(frame_height_bits.get()),
    )?;
    let max_frame_width = FrameWidth::from_minus_1(max_frame_width_minus_1);
    let max_frame_height = FrameHeight::from_minus_1(max_frame_height_minus_1);

    let (seq_cropping_window_present_flag, cropping_window) =
        parse_cropping_window(sr, max_frame_width, max_frame_height)?;

    let (
        seq_initial_display_delay_minus_1,
        decoder_model_info_present_flag,
        num_units_in_decoding_tick,
        seq_decoder_model_info_present_flag,
        decoder_model_info,
    ) = if single_picture_header_flag {
        sr.inferred_bool(
            "seq_initial_display_delay_present_flag",
            "single_picture_header_flag",
            false,
        );
        sr.inferred_bool(
            "decoder_model_info_present_flag",
            "single_picture_header_flag",
            false,
        );
        (None, false, None, false, None)
    } else {
        let seq_initial_display_delay_present_flag =
            sr.read_flag("seq_initial_display_delay_present_flag")?;
        let seq_initial_display_delay_minus_1 = if seq_initial_display_delay_present_flag {
            Some(sr.read_bits_u8("seq_initial_display_delay_minus_1", 4)?)
        } else {
            sr.absent(
                "seq_initial_display_delay_minus_1",
                "!seq_initial_display_delay_present_flag",
            );
            None
        };
        let decoder_model_info_present_flag = sr.read_flag("decoder_model_info_present_flag")?;
        if decoder_model_info_present_flag {
            let num_units_start = sr.rel_bit();
            let num_units_offset = sr.byte_offset();
            let num_units_bit_offset = sr.bit_offset();
            let num_units_in_decoding_tick = sr.read_bits("num_units_in_decoding_tick", 32)?;
            if num_units_in_decoding_tick == 0 {
                return sr.fail(
                    num_units_start,
                    Some("num_units_in_decoding_tick"),
                    invalid_sequence_header(
                        num_units_offset,
                        num_units_bit_offset,
                        SequenceHeaderErrorKind::TimingNumUnitsZero,
                    ),
                );
            }
            let seq_decoder_model_info_present_flag =
                sr.read_flag("seq_decoder_model_info_present_flag")?;
            let decoder_model_info = if seq_decoder_model_info_present_flag {
                Some(parse_sequence_decoder_model_info_with_reader(sr)?)
            } else {
                None
            };
            (
                seq_initial_display_delay_minus_1,
                true,
                Some(num_units_in_decoding_tick),
                seq_decoder_model_info_present_flag,
                decoder_model_info,
            )
        } else {
            sr.absent(
                "num_units_in_decoding_tick",
                "!decoder_model_info_present_flag",
            );
            (seq_initial_display_delay_minus_1, false, None, false, None)
        }
    };

    let dependency_maps =
        layer_dependency::parse_dependency_maps(sr, max_tlayer_id, max_mlayer_id)?;

    Ok(SequenceHeaderGeneral {
        seq_header_id,
        seq_profile_idc,
        single_picture_header_flag,
        seq_level_idx,
        seq_tier,
        chroma_format_idc,
        bit_depth_idc,
        seq_lcr_id,
        still_picture,
        max_tlayer_id,
        max_mlayer_id,
        seq_max_mlayer_count,
        monotonic_output_order_flag,
        frame_width_bits,
        frame_height_bits,
        max_frame_width,
        max_frame_height,
        seq_cropping_window_present_flag,
        cropping_window,
        seq_initial_display_delay_minus_1,
        decoder_model_info_present_flag,
        num_units_in_decoding_tick,
        seq_decoder_model_info_present_flag,
        decoder_model_info,
        mlayer_dependency_present_flag: dependency_maps.mlayer_dependency_present_flag,
        tlayer_dependency_present_flag: dependency_maps.tlayer_dependency_present_flag,
        multi_tlayer_dependency_map_present_flag: dependency_maps
            .multi_tlayer_dependency_map_present_flag,
        mlayer_dependency_map: dependency_maps.mlayer_dependency_map,
        tlayer_dependency_map: dependency_maps.tlayer_dependency_map,
    })
}

/// Full `sequence_header_obu()` model: general fields plus the child configs that follow them (AV2 v1.0.0 § 5.4.1). [`SequenceHeader::unimplemented_at`] records the owning Feature ID when parsing stops at a bounded, table-dependent child.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SequenceHeader {
    /// General §5.4.1 fields through the dependency maps.
    pub general: SequenceHeaderGeneral,
    /// `sequence_partition_config()` (§ 5.4.3).
    pub partition: Option<SequencePartitionConfig>,
    /// `sequence_segment_config()` (§ 5.4.4).
    pub segment: Option<SequenceSegmentConfig>,
    /// `sequence_intra_config()` (§ 5.4.5).
    pub intra: Option<SequenceIntraConfig>,
    /// `sequence_inter_config()` (§ 5.4.6).
    pub inter: Option<SequenceInterConfig>,
    /// `sequence_scc_config()` (§ 5.4.7).
    pub screen_content: Option<SequenceSccConfig>,
    /// `sequence_transform_quant_entropy_config()` (§ 5.4.8).
    pub transform_quant_entropy: Option<SequenceTqEntropyConfig>,
    /// `sequence_filter_config()` (§ 5.4.10).
    pub filter: Option<SequenceFilterConfig>,
    /// `sequence_tile_config()` (§ 5.4.2).
    pub tile: Option<SequenceTileConfig>,
    /// `film_grain_params_present` (§ 5.4.1), read after the child configs.
    pub film_grain_params_present: Option<bool>,
    /// Feature ID at which parsing stopped for a bounded, table-dependent child,
    /// or `None` if the whole sequence header was parsed.
    pub unimplemented_at: Option<&'static str>,
}

impl SequenceHeader {
    /// Returns `true` if the full sequence header (including `film_grain_params_present`) was parsed.
    #[must_use]
    pub const fn is_fully_parsed(&self) -> bool {
        self.unimplemented_at.is_none()
    }

    /// Returns `true` if all child configs required by frame-header core parsing and writing are present.
    #[inline]
    #[must_use]
    pub const fn is_core_ready(&self) -> bool {
        self.partition.is_some()
            && self.segment.is_some()
            && self.inter.is_some()
            && self.screen_content.is_some()
            && self.transform_quant_entropy.is_some()
            && self.filter.is_some()
            && self.tile.is_some()
    }

    /// Sample bit depth derived from `bit_depth_idc` (AV2 § 6.4.1 Table 6.3).
    #[inline]
    #[must_use]
    pub const fn bit_depth(&self) -> u8 {
        self.general.bit_depth_idc.bit_depth()
    }

    /// `NumPlanes = Monochrome ? 1 : 3` (AV2 § 6.4.1).
    #[inline]
    #[must_use]
    pub const fn num_planes(&self) -> u8 {
        if self.general.chroma_format_idc.is_monochrome() {
            1
        } else {
            3
        }
    }

    /// `MaxQ = lookup_maxq(bit_depth_idc)` (AV2 § 6.4.1 Table 6.3).
    #[inline]
    #[must_use]
    pub const fn max_q(&self) -> i32 {
        if self.bit_depth() == 8 { 255 } else { 303 }
    }

    fn base_delta_q(&self, chroma: bool, pick: fn(&SequenceTqEntropyConfig) -> u8) -> i32 {
        const DELTA_DCQUANT_MIN: i32 = (1 << 3) - (1 << 5) + 1;
        if chroma && self.general.chroma_format_idc.is_monochrome() {
            return 0;
        }
        self.transform_quant_entropy.as_ref().map_or(0, |tq| {
            if !chroma && tq.equal_ac_dc_q {
                0
            } else {
                DELTA_DCQUANT_MIN + i32::from(pick(tq))
            }
        })
    }

    /// Derived `BaseYDcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    #[must_use]
    pub fn base_y_dc_delta_q(&self) -> i32 {
        self.base_delta_q(false, |tq| tq.base_y_dc_delta_q)
    }

    /// Derived `BaseUVDcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    #[must_use]
    pub fn base_uv_dc_delta_q(&self) -> i32 {
        self.base_delta_q(true, |tq| tq.base_uv_dc_delta_q)
    }

    /// Derived `BaseUVAcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    #[must_use]
    pub fn base_uv_ac_delta_q(&self) -> i32 {
        self.base_delta_q(true, |tq| tq.base_uv_ac_delta_q)
    }

    /// Derives frame `SbSize` (AV2 § 5.18.2).
    #[inline]
    #[must_use]
    pub fn frame_sb_size(&self, frame_is_intra: bool) -> SuperblockSize {
        self.partition
            .as_ref()
            .map_or(SuperblockSize::Block64x64, |p| {
                p.frame_sb_size(frame_is_intra)
            })
    }

    /// Default frame dimensions `(max_frame_width, max_frame_height)`.
    #[inline]
    #[must_use]
    pub const fn default_frame_size(&self) -> crate::headers::frame::FrameSize {
        crate::headers::frame::FrameSize::new(
            self.general.max_frame_width.get(),
            self.general.max_frame_height.get(),
        )
    }

    /// Builds a minimal core-ready 8-bit 4:2:0 intra sequence header for tests and tools.
    #[must_use]
    pub fn minimal_intra(max_frame_width: u32, max_frame_height: u32) -> Option<Self> {
        let dim_bits = |max: u32| -> Option<u8> {
            (1..=(1u32 << 16))
                .contains(&max)
                .then(|| (u32::BITS - max.saturating_sub(1).leading_zeros()).max(1) as u8)
        };
        let fw_bits = dim_bits(max_frame_width)?;
        let fh_bits = dim_bits(max_frame_height)?;
        Some(Self {
            general: SequenceHeaderGeneral {
                seq_header_id: SequenceHeaderId::ZERO,
                seq_profile_idc: ProfileIdc::from_bits(0),
                single_picture_header_flag: false,
                seq_level_idx: LevelIdx::from_bits(31),
                seq_tier: Tier::Main,
                chroma_format_idc: ChromaFormatIdc::Yuv420,
                bit_depth_idc: BitDepthIdc::Eight,
                seq_lcr_id: LcrId::from_bits(0),
                still_picture: false,
                max_tlayer_id: TemporalLayerId::BASE,
                max_mlayer_id: EmbeddedLayerId::BASE,
                seq_max_mlayer_count: EmbeddedLayerCount::one(),
                monotonic_output_order_flag: false,
                frame_width_bits: FrameDimensionBits::from_minus_1(fw_bits - 1),
                frame_height_bits: FrameDimensionBits::from_minus_1(fh_bits - 1),
                max_frame_width: FrameWidth::from_minus_1(max_frame_width - 1),
                max_frame_height: FrameHeight::from_minus_1(max_frame_height - 1),
                seq_cropping_window_present_flag: false,
                cropping_window: CroppingWindow {
                    left: 0,
                    right: 0,
                    top: 0,
                    bottom: 0,
                },
                seq_initial_display_delay_minus_1: None,
                decoder_model_info_present_flag: false,
                num_units_in_decoding_tick: None,
                seq_decoder_model_info_present_flag: false,
                decoder_model_info: None,
                mlayer_dependency_present_flag: false,
                tlayer_dependency_present_flag: false,
                multi_tlayer_dependency_map_present_flag: false,
                mlayer_dependency_map: MLayerDependencyMap::default_for(EmbeddedLayerId::BASE),
                tlayer_dependency_map: TLayerDependencyMap::default_for(
                    TemporalLayerId::BASE,
                    EmbeddedLayerId::BASE,
                ),
            },
            partition: Some(SequencePartitionConfig {
                use_256x256_superblock: false,
                use_128x128_superblock: true,
                enable_sdp: false,
                enable_extended_sdp: false,
                enable_ext_partitions: false,
                enable_uneven_4way_partitions: false,
                reduce_pb_aspect_ratio: false,
                max_pb_aspect_ratio: 8,
            }),
            segment: Some(SequenceSegmentConfig {
                enable_ext_seg: false,
                max_segments: 8,
                seq_seg_info_present_flag: false,
                seq_allow_seg_info_change: None,
                segment_info: None,
            }),
            intra: Some(SequenceIntraConfig {
                enable_dip: false,
                enable_intra_edge_filter: false,
                enable_mrls: false,
                enable_cfl_intra: false,
                cfl_ds_filter_index: 0,
                enable_mhccp: false,
                enable_ibp: false,
            }),
            inter: Some(SequenceInterConfig {
                seq_enabled_motion_modes: [false; 5],
                seq_frame_motion_modes_present_flag: false,
                enable_six_param_warp_delta: false,
                enable_masked_compound: false,
                enable_ref_frame_mvs: false,
                reduced_ref_frame_mvs_mode: false,
                order_hint_bits: 4,
                enable_refmvbank: false,
                drl_reorder: DrlReorder::Disabled,
                explicit_ref_frame_map: false,
                num_ref_frames: 8,
                long_term_frame_id_bits: 0,
                seq_max_drl_bits_minus_1: 0,
                allow_frame_max_drl_bits: false,
                seq_max_bvp_drl_bits_minus_1: 0,
                allow_frame_max_bvp_drl_bits: false,
                num_same_ref_compound: 0,
                enable_tip: false,
                enable_tip_output: false,
                enable_tip_hole_fill: false,
                enable_mv_traj: false,
                enable_bawp: false,
                enable_cwp: false,
                enable_imp_msk_bld: false,
                enable_df_sub_pu: false,
                enable_tip_explicit_qp: false,
                enable_opfl_refine: 0,
                enable_refinemv: false,
                enable_tip_refinemv: false,
                enable_bru: false,
                enable_adaptive_mvd: false,
                enable_mvd_sign_derive: false,
                enable_flex_mvres: false,
                enable_global_motion: false,
                enable_short_refresh_frame_flags: false,
            }),
            screen_content: Some(SequenceSccConfig {
                seq_force_screen_content_tools: 0,
                seq_force_integer_mv: 0,
            }),
            transform_quant_entropy: Some(SequenceTqEntropyConfig {
                base_y_dc_delta_q: 23,
                base_uv_dc_delta_q: 23,
                base_uv_ac_delta_q: 23,
                ..SequenceTqEntropyConfig::default()
            }),
            filter: Some(SequenceFilterConfig::default()),
            tile: Some(SequenceTileConfig {
                seq_tile_info_present_flag: false,
                allow_tile_info_change: None,
                params: None,
                seq_sb_col_starts: std::sync::Arc::from([]),
                seq_sb_row_starts: std::sync::Arc::from([]),
            }),
            film_grain_params_present: Some(false),
            unimplemented_at: None,
        })
    }

    /// Builds a minimal single-picture intra sequence header for tests and tools.
    #[must_use]
    pub fn minimal_intra_single_picture(
        max_frame_width: u32,
        max_frame_height: u32,
    ) -> Option<Self> {
        let mut seq = Self::minimal_intra(max_frame_width, max_frame_height)?;
        seq.general.single_picture_header_flag = true;
        seq.general.still_picture = true;
        seq.general.monotonic_output_order_flag = true;
        if let Some(inter) = seq.inter.as_mut() {
            inter.order_hint_bits = 0;
            inter.num_ref_frames = 2;
        }
        if let Some(scc) = seq.screen_content.as_mut() {
            scc.seq_force_screen_content_tools = 2;
            scc.seq_force_integer_mv = 2;
        }
        if let Some(tq) = seq.transform_quant_entropy.as_mut() {
            tq.enable_avg_cdf = true;
            tq.avg_cdf_type = 1;
        }
        Some(seq)
    }
}

/// Parses the full `sequence_header_obu()` syntax, including the child config
/// structures (AV2 v1.0.0 § 5.4.1).
///
/// # Errors
/// Returns typed [`Error`] values for EOF, malformed descriptors, or local § 6.4 conformance violations.
pub fn parse_sequence_header(reader: &mut BitReader<'_>) -> Result<SequenceHeader> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_sequence_header_with_reader(&mut sr)
}

/// Parses the full `sequence_header_obu()` syntax (AV2 v1.0.0 § 5.4.1) while
/// reporting syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns typed [`Error`] values for EOF, malformed descriptors, or local § 6.4 conformance violations.
pub fn parse_sequence_header_observed(
    reader: &mut BitReader<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<SequenceHeader> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_sequence_header_with_reader(&mut sr)
}

pub(crate) fn parse_sequence_header_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceHeader> {
    sr.in_struct("sequence_header_obu", Some("5.4.1"), |sr| {
        let general = parse_sequence_header_general_with_reader(sr)?;
        let monochrome = general.chroma_format_idc.is_monochrome();
        let single_picture = general.single_picture_header_flag;

        let partition = child_configs::parse_sequence_partition_config_with_reader(
            sr,
            monochrome,
            single_picture,
        )?;
        let seq_sb_size = partition.seq_sb_size();

        let segment = child_configs::parse_sequence_segment_config_with_reader(sr)?;
        let intra = child_configs::parse_sequence_intra_config_with_reader(sr, monochrome)?;
        let inter = child_configs::parse_sequence_inter_config_with_reader(sr, single_picture)?;
        let screen_content =
            child_configs::parse_sequence_scc_config_with_reader(sr, single_picture)?;
        let transform_quant_entropy =
            child_configs::parse_sequence_transform_quant_entropy_config_with_reader(
                sr,
                monochrome,
                single_picture,
            )?;
        let filter = child_configs::parse_sequence_filter_config_with_reader(
            sr,
            single_picture,
            seq_sb_size,
        )?;

        let tile_params_input = TileParamsInput {
            frame_width: general.max_frame_width.get(),
            frame_height: general.max_frame_height.get(),
            uniform_sb_size: seq_sb_size,
            sb_size: seq_sb_size,
            is_bridge: false,
            seq_tier: general.seq_tier,
            seq_level_idx: general.seq_level_idx,
        };
        let tile = child_configs::parse_sequence_tile_config_with_reader(sr, tile_params_input)?;

        let unimplemented_at = tile.unimplemented_at();
        let film_grain_params_present = if unimplemented_at.is_none() {
            Some(sr.read_flag("film_grain_params_present")?)
        } else {
            None
        };

        Ok(SequenceHeader {
            general,
            partition: Some(partition),
            segment: Some(segment),
            intra: Some(intra),
            inter: Some(inter),
            screen_content: Some(screen_content),
            transform_quant_entropy: Some(transform_quant_entropy),
            filter: Some(filter),
            tile: Some(tile),
            film_grain_params_present,
            unimplemented_at,
        })
    })
}

/// `timing_info()` (AV2 v1.0.0 § 5.4.12 / § 6.4.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingInfo {
    /// `num_units_in_display_tick` (must be greater than 0).
    pub num_units_in_display_tick: u32,
    /// `time_scale` (must be greater than 0).
    pub time_scale: u32,
    /// `equal_picture_interval`.
    pub equal_picture_interval: bool,
    /// `num_ticks_per_picture_minus_1`, present when `equal_picture_interval`.
    pub num_ticks_per_picture_minus_1: Option<u32>,
}

/// Parses `timing_info()` (AV2 v1.0.0 § 5.4.12) and enforces local § 6.4.12 ranges.
///
/// # Errors
/// Returns [`Error::InvalidSequenceHeader`] for zero `num_units_in_display_tick`, zero `time_scale`, or an out-of-range `num_ticks_per_picture_minus_1`, and [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_timing_info(reader: &mut BitReader<'_>) -> Result<TimingInfo> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_timing_info_with_reader(&mut sr)
}

/// Parses `timing_info()` (AV2 v1.0.0 § 5.4.12) while reporting syntax fields
/// and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::InvalidSequenceHeader`] or [`Error::UnexpectedEof`].
pub fn parse_timing_info_observed(
    reader: &mut BitReader<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<TimingInfo> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_timing_info_with_reader(&mut sr)
}

pub(crate) fn parse_timing_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<TimingInfo> {
    sr.in_struct("timing_info", Some("5.4.12"), |sr| {
        let display_tick_start = sr.rel_bit();
        let display_tick_offset = sr.byte_offset();
        let display_tick_bit_offset = sr.bit_offset();
        let num_units_in_display_tick = sr.read_bits("num_units_in_display_tick", 32)?;
        if num_units_in_display_tick == 0 {
            return sr.fail(
                display_tick_start,
                Some("num_units_in_display_tick"),
                invalid_sequence_header(
                    display_tick_offset,
                    display_tick_bit_offset,
                    SequenceHeaderErrorKind::TimingDisplayTickZero,
                ),
            );
        }

        let time_scale_start = sr.rel_bit();
        let time_scale_offset = sr.byte_offset();
        let time_scale_bit_offset = sr.bit_offset();
        let time_scale = sr.read_bits("time_scale", 32)?;
        if time_scale == 0 {
            return sr.fail(
                time_scale_start,
                Some("time_scale"),
                invalid_sequence_header(
                    time_scale_offset,
                    time_scale_bit_offset,
                    SequenceHeaderErrorKind::TimingTimeScaleZero,
                ),
            );
        }

        let equal_picture_interval = sr.read_flag("equal_picture_interval")?;
        let num_ticks_per_picture_minus_1 = if equal_picture_interval {
            let ticks_start = sr.rel_bit();
            let ticks_offset = sr.byte_offset();
            let ticks_bit_offset = sr.bit_offset();
            let value = sr.read_uvlc("num_ticks_per_picture_minus_1")?;
            if value == u32::MAX {
                return sr.fail(
                    ticks_start,
                    Some("num_ticks_per_picture_minus_1"),
                    invalid_sequence_header(
                        ticks_offset,
                        ticks_bit_offset,
                        SequenceHeaderErrorKind::TimingNumTicksOutOfRange,
                    ),
                );
            }
            Some(value)
        } else {
            sr.absent("num_ticks_per_picture_minus_1", "!equal_picture_interval");
            None
        };

        Ok(TimingInfo {
            num_units_in_display_tick,
            time_scale,
            equal_picture_interval,
            num_ticks_per_picture_minus_1,
        })
    })
}

/// `seq_decoder_model_info()` (AV2 v1.0.0 § 5.4.13 / § 6.4.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceDecoderModelInfo {
    /// `decoder_buffer_delay`.
    pub decoder_buffer_delay: u32,
    /// `encoder_buffer_delay`.
    pub encoder_buffer_delay: u32,
    /// `low_delay_mode_flag`.
    pub low_delay_mode_flag: bool,
}

/// Parses `seq_decoder_model_info()` (AV2 v1.0.0 § 5.4.13).
///
/// # Errors
/// Returns descriptor errors or [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_sequence_decoder_model_info(
    reader: &mut BitReader<'_>,
) -> Result<SequenceDecoderModelInfo> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_sequence_decoder_model_info_with_reader(&mut sr)
}

/// Parses `seq_decoder_model_info()` (AV2 v1.0.0 § 5.4.13) while reporting
/// syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns descriptor errors or [`Error::UnexpectedEof`].
pub fn parse_sequence_decoder_model_info_observed(
    reader: &mut BitReader<'_>,
    observer: &mut dyn SyntaxObserver,
) -> Result<SequenceDecoderModelInfo> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_sequence_decoder_model_info_with_reader(&mut sr)
}

pub(crate) fn parse_sequence_decoder_model_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceDecoderModelInfo> {
    sr.in_struct("seq_decoder_model_info", Some("5.4.13"), |sr| {
        let decoder_buffer_delay = sr.read_uvlc("decoder_buffer_delay")?;
        let encoder_buffer_delay = sr.read_uvlc("encoder_buffer_delay")?;
        let low_delay_mode_flag = sr.read_flag("low_delay_mode_flag")?;

        Ok(SequenceDecoderModelInfo {
            decoder_buffer_delay,
            encoder_buffer_delay,
            low_delay_mode_flag,
        })
    })
}

fn parse_cropping_window<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    max_frame_width: FrameWidth,
    max_frame_height: FrameHeight,
) -> Result<(bool, CroppingWindow)> {
    let seq_cropping_window_present_flag = sr.read_flag("seq_cropping_window_present_flag")?;
    if !seq_cropping_window_present_flag {
        sr.inferred_u64(
            "seq_cropping_win_left_offset",
            "!seq_cropping_window_present_flag",
            0,
        );
        sr.inferred_u64(
            "seq_cropping_win_right_offset",
            "!seq_cropping_window_present_flag",
            0,
        );
        sr.inferred_u64(
            "seq_cropping_win_top_offset",
            "!seq_cropping_window_present_flag",
            0,
        );
        sr.inferred_u64(
            "seq_cropping_win_bottom_offset",
            "!seq_cropping_window_present_flag",
            0,
        );
        return Ok((false, CroppingWindow::default()));
    }

    let left = read_checked_crop(
        sr,
        "seq_cropping_win_left_offset",
        max_frame_width.minus_1(),
        SequenceHeaderErrorKind::CropLeftOutOfRange,
    )?;
    let right = read_checked_crop(
        sr,
        "seq_cropping_win_right_offset",
        max_frame_width.minus_1(),
        SequenceHeaderErrorKind::CropRightOutOfRange,
    )?;
    let top = read_checked_crop(
        sr,
        "seq_cropping_win_top_offset",
        max_frame_height.minus_1(),
        SequenceHeaderErrorKind::CropTopOutOfRange,
    )?;
    let bottom = read_checked_crop(
        sr,
        "seq_cropping_win_bottom_offset",
        max_frame_height.minus_1(),
        SequenceHeaderErrorKind::CropBottomOutOfRange,
    )?;
    Ok((
        true,
        CroppingWindow {
            left,
            right,
            top,
            bottom,
        },
    ))
}

fn read_checked_crop<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
    max_minus_1: u32,
    kind: SequenceHeaderErrorKind,
) -> Result<u32> {
    let start = sr.rel_bit();
    let offset = sr.byte_offset();
    let bit_offset = sr.bit_offset();
    let value = sr.read_uvlc(name)?;
    if value > max_minus_1 {
        return sr.fail(
            start,
            Some(name),
            invalid_sequence_header(offset, bit_offset, kind),
        );
    }
    Ok(value)
}

fn invalid_sequence_header(
    offset: ByteOffset,
    bit_offset: BitOffset,
    kind: SequenceHeaderErrorKind,
) -> Error {
    Error::InvalidSequenceHeader {
        offset,
        bit_offset,
        kind,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proptests;
