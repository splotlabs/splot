// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header syntax model (AV2 v1.0.0 § 5.4).

use crate::bitio::BitReader;
use crate::error::{Error, Result, SequenceHeaderErrorKind};
use crate::headers::frame::ceil_log2;
use crate::span::{BitOffset, ByteOffset};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tile::TileParamsInput;
use crate::types::{EmbeddedLayerId, TemporalLayerId};
mod child_configs;
pub(crate) mod layer_dependency;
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
    MAX_NUM_MLAYERS, MAX_NUM_TLAYERS, MLayerDependencyMap, MLayerPresenceMap, SwitchRiskWindow,
    TLayerDependencyMap,
};
pub use profile::ProfileIdc;
/// `MAX_SEQ_NUM` for `seq_header_id` validation (AV2 v1.0.0 § 6.4.1).
pub const MAX_SEQ_NUM: u32 = 16;
macro_rules! u8_newtype {
    ($($(#[$meta:meta])* $name:ident $(, derive($($d:ident),+))?;)+) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash $(, $($d),+)?)]
            pub struct $name(u8);
            impl $name {
                /// Returns the raw value.
                pub const fn get(self) -> u8 { self.0 }
            }
        )+
    };
}
u8_newtype! {
    /// `seq_header_id` (AV2 § 5.4.1 / § 6.4.1).
    SequenceHeaderId;
    /// `seq_level_idx` (AV2 § 5.4.1).
    LevelIdx;
    /// `seq_lcr_id` (AV2 § 5.4.1).
    LcrId, derive(Default);
    /// Number of bits used for a frame dimension syntax element (AV2 § 5.4.1).
    FrameDimensionBits;
    /// `SeqMaxMlayerCnt`, derived from `seq_max_mlayer_cnt_minus_1`.
    EmbeddedLayerCount;
}
impl SequenceHeaderId {
    /// Sequence header id `0`.
    pub const ZERO: Self = Self(0);
    /// Creates a sequence-header id if `value < MAX_SEQ_NUM`.
    pub const fn try_new(value: u32) -> Option<Self> {
        if value < MAX_SEQ_NUM {
            Some(Self(value as u8))
        } else {
            None
        }
    }
}
impl LevelIdx {
    /// Creates a level index from the 5-bit `seq_level_idx` field.
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }
    /// Returns `true` when `seq_tier` is coded (§ 5.4.1).
    pub const fn codes_tier(self, single_picture_header_flag: bool) -> bool {
        self.0 > 3 && !single_picture_header_flag
    }
}
impl LcrId {
    /// Creates an LCR id from the 3-bit `seq_lcr_id` field.
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }
}
impl FrameDimensionBits {
    /// Creates the bit count from `frame_*_bits_minus_1`.
    pub const fn from_minus_1(value: u8) -> Self {
        Self(value + 1)
    }
}
impl EmbeddedLayerCount {
    /// Creates a count if `minus_1 <= max_mlayer_id`.
    pub const fn try_from_minus_1(minus_1: u32, max_mlayer_id: EmbeddedLayerId) -> Option<Self> {
        if minus_1 <= max_mlayer_id.get() as u32 {
            Some(Self((minus_1 + 1) as u8))
        } else {
            None
        }
    }
    /// Creates a count for the inferred single-layer case.
    pub const fn one() -> Self {
        Self(1)
    }
}
pub_enums! {
    /// `seq_tier` (AV2 § 5.4.1 / § 6.4.1).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum Tier {
        /// Value 0.
        #[default] Main,
        /// Value 1, with higher bitrate limits.
        High,
    }
    /// `chroma_format_idc` values from AV2 Table 6.2.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum ChromaFormatIdc {
        /// Value 0.
        Yuv420,
        /// Value 1: luma only.
        Monochrome,
        /// Value 2.
        Yuv444,
        /// Value 3.
        Yuv422,
    }
    /// `bit_depth_idc` values from AV2 Table 6.3.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum BitDepthIdc {
        /// Value 0: 10 bits for each sample.
        Ten,
        /// Value 1: 8 bits for each sample.
        Eight,
    }
}
impl Tier {
    /// Creates a tier from the 1-bit `seq_tier` field.
    pub const fn from_bit(bit: u8) -> Self {
        if bit == 0 { Self::Main } else { Self::High }
    }
}
impl ChromaFormatIdc {
    /// Creates a chroma format from `chroma_format_idc`.
    pub const fn try_new(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Yuv420,
            1 => Self::Monochrome,
            2 => Self::Yuv444,
            3 => Self::Yuv422,
            _ => return None,
        })
    }
    /// Returns the raw `chroma_format_idc` value.
    pub const fn get(self) -> u8 {
        self as u8
    }
    /// Returns `true` for `CHROMA_FORMAT_400`.
    pub const fn is_monochrome(self) -> bool {
        matches!(self, Self::Monochrome)
    }
    /// Returns `(SubsamplingX, SubsamplingY)` (§ 6.4.1).
    #[inline]
    pub const fn subsampling(self) -> (bool, bool) {
        match self {
            Self::Yuv420 | Self::Monochrome => (true, true),
            Self::Yuv422 => (true, false),
            Self::Yuv444 => (false, false),
        }
    }
}
impl BitDepthIdc {
    /// Creates a bit-depth id from `bit_depth_idc`.
    pub const fn try_new(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Ten),
            1 => Some(Self::Eight),
            _ => None,
        }
    }
    /// Returns the raw `bit_depth_idc` value.
    pub const fn get(self) -> u8 {
        self as u8
    }
    /// Returns the sample bit depth derived by AV2 Table 6.3.
    pub const fn bit_depth(self) -> u8 {
        if matches!(self, Self::Ten) { 10 } else { 8 }
    }
}
macro_rules! define_frame_dim {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u32);
        impl $name {
            /// Creates a dimension from its `*_minus_1` syntax element.
            pub const fn from_minus_1(value: u32) -> Self { Self(value + 1) }
            /// Returns the dimension in pixels.
            pub const fn get(self) -> u32 { self.0 }
            /// Returns the dimension minus 1.
            pub const fn minus_1(self) -> u32 { self.0 - 1 }
        }
    };
}
define_frame_dim!(
    /// Maximum frame width derived from `max_frame_width_minus_1`.
    FrameWidth
);
define_frame_dim!(
    /// Maximum frame height derived from `max_frame_height_minus_1`.
    FrameHeight
);
pub_structs! {
    /// Cropping window offsets of a sequence header (§ 5.4.1) or `lcr_rep_info()` (§ 5.8.7).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct CroppingWindow {
        /// Columns to remove at the left edge.
        pub left: u32,
        /// Columns to remove at the right edge.
        pub right: u32,
        /// Rows to remove at the top edge.
        pub top: u32,
        /// Rows to remove at the bottom edge.
        pub bottom: u32,
    }
    /// Parsed general sequence-header fields through AV2 § 5.4.1 dependency maps.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.4.1")]
    pub struct SequenceHeaderGeneral {
        pub seq_header_id: SequenceHeaderId, pub seq_profile_idc: ProfileIdc,
        pub single_picture_header_flag: bool, pub seq_level_idx: LevelIdx, pub seq_tier: Tier,
        pub chroma_format_idc: ChromaFormatIdc, pub bit_depth_idc: BitDepthIdc,
        pub seq_lcr_id: LcrId, pub still_picture: bool, pub max_tlayer_id: TemporalLayerId,
        pub max_mlayer_id: EmbeddedLayerId,
        /// `SeqMaxMlayerCnt`.
        pub seq_max_mlayer_count: EmbeddedLayerCount,
        pub monotonic_output_order_flag: bool,
        /// `frame_width_bits_minus_1 + 1`.
        pub frame_width_bits: FrameDimensionBits,
        /// `frame_height_bits_minus_1 + 1`.
        pub frame_height_bits: FrameDimensionBits,
        /// `max_frame_width_minus_1 + 1` in luma samples.
        pub max_frame_width: FrameWidth,
        /// `max_frame_height_minus_1 + 1` in luma samples.
        pub max_frame_height: FrameHeight,
        pub seq_cropping_window_present_flag: bool,
        /// Offsets of the window; 0 without `seq_cropping_window_present_flag`.
        pub cropping_window: CroppingWindow,
        pub seq_initial_display_delay_minus_1: Option<u8>,
        pub decoder_model_info_present_flag: bool, pub num_units_in_decoding_tick: Option<u32>,
        pub seq_decoder_model_info_present_flag: bool,
        /// `None` without `seq_decoder_model_info_present_flag`.
        pub decoder_model_info: Option<SequenceDecoderModelInfo>,
        pub mlayer_dependency_present_flag: bool, pub tlayer_dependency_present_flag: bool,
        pub multi_tlayer_dependency_map_present_flag: bool,
        /// `MLayerDependencyMap`: embedded layers that each embedded layer depends on.
        pub mlayer_dependency_map: MLayerDependencyMap,
        /// `TLayerDependencyMap`: temporal layers that each temporal layer depends on.
        pub tlayer_dependency_map: TLayerDependencyMap,
    }
    /// Full `sequence_header_obu()` model (AV2 § 5.4.1).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct SequenceHeader {
        /// Fields before the tool configurations (§ 5.4.1).
        pub general: SequenceHeaderGeneral,
        /// Superblock size and partitions (§ 5.4.3).
        pub partition: SequencePartitionConfig,
        /// Segmentation (§ 5.4.4).
        pub segment: SequenceSegmentConfig,
        /// Intra prediction (§ 5.4.5).
        pub intra: SequenceIntraConfig,
        /// Inter prediction and reference frames (§ 5.4.6).
        pub inter: SequenceInterConfig,
        /// Screen content tools (§ 5.4.7).
        pub screen_content: SequenceSccConfig,
        /// Transforms, quantizers and CDFs (§ 5.4.8).
        pub transform_quant_entropy: SequenceTqEntropyConfig,
        /// Loop filters (§ 5.4.10).
        pub filter: SequenceFilterConfig,
        /// Default tile layout (§ 5.4.2).
        pub tile: SequenceTileConfig,
        /// `film_grain_params_present`; `None` when the parser stopped before it.
        pub film_grain_params_present: Option<bool>,
        /// Feature ID where the parser stopped; `None` for a complete parse.
        pub unimplemented_at: Option<&'static str>,
    }
    /// `timing_info()` (AV2 § 5.4.12 / § 6.4.12).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.4.12")]
    pub struct TimingInfo {
        pub num_units_in_display_tick: u32, pub time_scale: u32,
        pub equal_picture_interval: bool, pub num_ticks_per_picture_minus_1: Option<u32>,
    }
}
/// `seq_decoder_model_info()` (AV2 § 5.4.13 / § 6.4.13).
pub type SequenceDecoderModelInfo = crate::headers::DecoderModelInfo;
impl CroppingWindow {
    /// Whether the window fits a `width x height` frame of `chroma` (§ 6.4.1 / § 6.17.4.4).
    pub fn fits(&self, width: u32, height: u32, chroma: ChromaFormatIdc) -> bool {
        let (sub_x, sub_y) = match chroma {
            ChromaFormatIdc::Yuv420 => (1, 1),
            ChromaFormatIdc::Yuv422 => (1, 0),
            ChromaFormatIdc::Yuv444 | ChromaFormatIdc::Monochrome => (0, 0),
        };
        let ok = |a: u32, b: u32, s: u32, sub: u32| {
            a < s
                && b < s
                && u64::from(a) + u64::from(b) < u64::from(s)
                && a.trailing_zeros() >= sub
        };
        ok(self.left, self.right, width, sub_x) && ok(self.top, self.bottom, height, sub_y)
    }
}
noop_parsers! {
    /// Parses the general sequence-header syntax through dependency maps (AV2 § 5.4.1).
    parse_sequence_header_general() -> SequenceHeaderGeneral => parse_sequence_header_general_with_reader;
    /// Parses `timing_info()` (AV2 § 5.4.12) and enforces local § 6.4.12 ranges.
    parse_timing_info() -> TimingInfo => parse_timing_info_with_reader;
    /// Parses `seq_decoder_model_info()` (AV2 § 5.4.13).
    parse_sequence_decoder_model_info() -> SequenceDecoderModelInfo => parse_sequence_decoder_model_info_with_reader;
}
pub(crate) fn parse_sequence_header_general_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceHeaderGeneral> {
    use SequenceHeaderErrorKind as K;
    let seq_header_id =
        sr.read_checked_uvlc("seq_header_id", SequenceHeaderId::try_new, |o, b| {
            invalid_sequence_header(o, b, K::SeqHeaderIdOutOfRange)
        })?;
    sr_lets! { sr;
        u8(5) p_idc = "seq_profile_idc", flag single_picture_header_flag, u8(5) l_idx = "seq_level_idx",
    }
    let (seq_profile_idc, seq_level_idx) =
        (ProfileIdc::from_bits(p_idc), LevelIdx::from_bits(l_idx));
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
    let chroma_format_idc =
        sr.read_checked_uvlc("chroma_format_idc", ChromaFormatIdc::try_new, |o, b| {
            invalid_sequence_header(o, b, K::ChromaFormatOutOfRange)
        })?;
    let bit_depth_idc = sr.read_checked_uvlc("bit_depth_idc", BitDepthIdc::try_new, |o, b| {
        invalid_sequence_header(o, b, K::BitDepthOutOfRange)
    })?;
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
        sr.inferred_u64s(
            "single_picture_header_flag",
            &[
                ("max_tlayer_id", 0),
                ("max_mlayer_id", 0),
                ("seq_max_mlayer_cnt_minus_1", 0),
            ],
        );
        sr.inferred_bool(
            "monotonic_output_order_flag",
            "single_picture_header_flag",
            true,
        );
        (
            LcrId::from_bits(0),
            true,
            TemporalLayerId::BASE,
            EmbeddedLayerId::BASE,
            EmbeddedLayerCount::one(),
            true,
        )
    } else {
        sr_lets! { sr; u8(3) lcr = "seq_lcr_id", flag still_picture, u8(2) max_t = "max_tlayer_id", u8(3) max_m = "max_mlayer_id", }
        let (max_tlayer_id, max_mlayer_id) = (
            TemporalLayerId::from_bits(max_t),
            EmbeddedLayerId::from_bits(max_m),
        );
        let count = if max_m > 0 {
            let pos = sr.pos();
            let raw = sr.read_bits(
                "seq_max_mlayer_cnt_minus_1",
                ceil_log2(u32::from(max_m) + 1),
            )?;
            let Some(c) = EmbeddedLayerCount::try_from_minus_1(raw, max_mlayer_id) else {
                return sr.fail_at(pos, Some("seq_max_mlayer_cnt_minus_1"), |o, b| {
                    invalid_sequence_header(o, b, K::SeqMaxMlayerCountOutOfRange)
                });
            };
            c
        } else {
            sr.inferred_u64("seq_max_mlayer_cnt_minus_1", "max_mlayer_id == 0", 0);
            EmbeddedLayerCount::one()
        };
        (
            LcrId::from_bits(lcr),
            still_picture,
            max_tlayer_id,
            max_mlayer_id,
            count,
            sr.read_flag("monotonic_output_order_flag")?,
        )
    };
    sr_lets! { sr; u8(4) wb_m1 = "frame_width_bits_minus_1", u8(4) hb_m1 = "frame_height_bits_minus_1", }
    let (frame_width_bits, frame_height_bits) = (
        FrameDimensionBits::from_minus_1(wb_m1),
        FrameDimensionBits::from_minus_1(hb_m1),
    );
    let max_frame_width = FrameWidth::from_minus_1(
        sr.read_bits("max_frame_width_minus_1", u32::from(frame_width_bits.get()))?,
    );
    let max_frame_height = FrameHeight::from_minus_1(sr.read_bits(
        "max_frame_height_minus_1",
        u32::from(frame_height_bits.get()),
    )?);
    let (seq_cropping_window_present_flag, cropping_window) =
        parse_cropping_window(sr, max_frame_width, max_frame_height)?;
    let (
        seq_initial_display_delay_minus_1,
        decoder_model_info_present_flag,
        num_units_in_decoding_tick,
        seq_decoder_model_info_present_flag,
        decoder_model_info,
    ) = if single_picture_header_flag {
        sr.inferred_bools(
            "single_picture_header_flag",
            &[
                ("seq_initial_display_delay_present_flag", false),
                ("decoder_model_info_present_flag", false),
            ],
        );
        (None, false, None, false, None)
    } else {
        let delay_present = sr.read_flag("seq_initial_display_delay_present_flag")?;
        let delay = sr.read_opt_bits_u8(
            delay_present,
            "seq_initial_display_delay_minus_1",
            4,
            "!seq_initial_display_delay_present_flag",
        )?;
        let dm_present = sr.read_flag("decoder_model_info_present_flag")?;
        if dm_present {
            let tick =
                read_nonzero_seq_u32(sr, "num_units_in_decoding_tick", K::TimingNumUnitsZero)?;
            let seq_dm = sr.read_flag("seq_decoder_model_info_present_flag")?;
            let dm = sr.read_if(seq_dm, parse_sequence_decoder_model_info_with_reader)?;
            (delay, true, Some(tick), seq_dm, dm)
        } else {
            sr.absent(
                "num_units_in_decoding_tick",
                "!decoder_model_info_present_flag",
            );
            (delay, false, None, false, None)
        }
    };
    let dep = layer_dependency::parse_dependency_maps(sr, max_tlayer_id, max_mlayer_id)?;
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
        mlayer_dependency_present_flag: dep.mlayer_dependency_present_flag,
        tlayer_dependency_present_flag: dep.tlayer_dependency_present_flag,
        multi_tlayer_dependency_map_present_flag: dep.multi_tlayer_dependency_map_present_flag,
        mlayer_dependency_map: dep.mlayer_dependency_map,
        tlayer_dependency_map: dep.tlayer_dependency_map,
    })
}
impl SequenceHeader {
    /// Returns `true` if the full sequence header was parsed.
    pub const fn is_fully_parsed(&self) -> bool {
        self.unimplemented_at.is_none()
    }
    /// Sample bit depth derived from `bit_depth_idc` (AV2 Table 6.3).
    #[inline]
    pub const fn bit_depth(&self) -> u8 {
        self.general.bit_depth_idc.bit_depth()
    }
    /// `NumPlanes = Monochrome ? 1 : 3` (AV2 § 6.4.1).
    #[inline]
    pub const fn num_planes(&self) -> u8 {
        if self.general.chroma_format_idc.is_monochrome() {
            1
        } else {
            3
        }
    }
    /// `MaxQ = lookup_maxq(bit_depth_idc)` (AV2 Table 6.3).
    #[inline]
    pub const fn max_q(&self) -> i32 {
        if self.bit_depth() == 8 { 255 } else { 303 }
    }
    fn base_delta_q(&self, chroma: bool, pick: fn(&SequenceTqEntropyConfig) -> u8) -> i32 {
        const DELTA_DCQUANT_MIN: i32 = (1 << 3) - (1 << 5) + 1;
        if chroma && self.general.chroma_format_idc.is_monochrome() {
            return 0;
        }
        let tq = &self.transform_quant_entropy;
        if !chroma && tq.equal_ac_dc_q {
            0
        } else {
            DELTA_DCQUANT_MIN + i32::from(pick(tq))
        }
    }
    /// Derived `BaseYDcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    pub fn base_y_dc_delta_q(&self) -> i32 {
        self.base_delta_q(false, |t| t.base_y_dc_delta_q)
    }
    /// Derived `BaseUVDcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    pub fn base_uv_dc_delta_q(&self) -> i32 {
        self.base_delta_q(true, |t| t.base_uv_dc_delta_q)
    }
    /// Derived `BaseUVAcDeltaQ` (AV2 § 5.4.8).
    #[inline]
    pub fn base_uv_ac_delta_q(&self) -> i32 {
        self.base_delta_q(true, |t| t.base_uv_ac_delta_q)
    }
    /// Derives frame `SbSize` (AV2 § 5.18.2).
    #[inline]
    pub fn frame_sb_size(&self, frame_is_intra: bool) -> SuperblockSize {
        self.partition.frame_sb_size(frame_is_intra)
    }
    /// Default frame dimensions `(max_frame_width, max_frame_height)`.
    #[inline]
    pub const fn default_frame_size(&self) -> crate::headers::frame::FrameSize {
        crate::headers::frame::FrameSize::new(
            self.general.max_frame_width.get(),
            self.general.max_frame_height.get(),
        )
    }
    /// Builds a minimal core-ready 8-bit 4:2:0 intra sequence header for tests and tools.
    pub fn minimal_intra(w: u32, h: u32) -> Option<Self> {
        let bits = |m: u32| {
            (1..=(1u32 << 16))
                .contains(&m)
                .then(|| (u32::BITS - m.saturating_sub(1).leading_zeros()).max(1) as u8)
        };
        let (wb, hb) = (bits(w)?, bits(h)?);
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
                frame_width_bits: FrameDimensionBits::from_minus_1(wb - 1),
                frame_height_bits: FrameDimensionBits::from_minus_1(hb - 1),
                max_frame_width: FrameWidth::from_minus_1(w - 1),
                max_frame_height: FrameHeight::from_minus_1(h - 1),
                seq_cropping_window_present_flag: false,
                cropping_window: CroppingWindow::default(),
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
            partition: SequencePartitionConfig {
                use_128x128_superblock: true,
                max_pb_aspect_ratio: 8,
                ..SequencePartitionConfig::default()
            },
            segment: SequenceSegmentConfig {
                max_segments: 8,
                ..SequenceSegmentConfig::default()
            },
            intra: SequenceIntraConfig::default(),
            inter: SequenceInterConfig {
                order_hint_bits: 4,
                num_ref_frames: 8,
                ..SequenceInterConfig::default()
            },
            screen_content: SequenceSccConfig {
                seq_force_screen_content_tools: 0,
                seq_force_integer_mv: 2,
            },
            transform_quant_entropy: SequenceTqEntropyConfig {
                base_y_dc_delta_q: 23,
                base_uv_dc_delta_q: 23,
                base_uv_ac_delta_q: 23,
                ..SequenceTqEntropyConfig::default()
            },
            filter: SequenceFilterConfig::default(),
            tile: SequenceTileConfig::default(),
            film_grain_params_present: Some(false),
            unimplemented_at: None,
        })
    }
}
/// Parses the full `sequence_header_obu()` syntax (AV2 § 5.4.1).
///
/// # Errors
/// Returns typed [`Error`] values for EOF, malformed descriptors, or § 6.4 violations.
pub fn parse_sequence_header(reader: &mut BitReader<'_>) -> Result<SequenceHeader> {
    parse_sequence_header_reusing(reader, None)
}
/// Parses a sequence header and shares identical tile starts with the previous header.
///
/// # Errors
/// Returns the same errors as [`parse_sequence_header`].
#[doc(hidden)]
pub fn parse_sequence_header_reusing(
    reader: &mut BitReader<'_>,
    previous: Option<&SequenceHeader>,
) -> Result<SequenceHeader> {
    SyntaxReader::with_noop(reader, |sr| parse_sequence_header_with_reader(sr, previous))
}
pub(crate) fn parse_sequence_header_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    previous: Option<&SequenceHeader>,
) -> Result<SequenceHeader> {
    sr.in_struct("sequence_header_obu", Some("5.4.1"), |sr| {
        let general = parse_sequence_header_general_with_reader(sr)?;
        let (mono, sp) = (
            general.chroma_format_idc.is_monochrome(),
            general.single_picture_header_flag,
        );
        let partition = child_configs::parse_sequence_partition_config_with_reader(sr, mono, sp)?;
        let sb = partition.seq_sb_size();
        let segment = child_configs::parse_sequence_segment_config_with_reader(sr)?;
        let intra = child_configs::parse_sequence_intra_config_with_reader(sr, mono)?;
        let inter = child_configs::parse_sequence_inter_config_with_reader(sr, sp)?;
        let screen_content = child_configs::parse_sequence_scc_config_with_reader(sr, sp)?;
        let tqe =
            child_configs::parse_sequence_transform_quant_entropy_config_with_reader(sr, mono, sp)?;
        let filter = child_configs::parse_sequence_filter_config_with_reader(sr, sp, sb)?;
        let tile = child_configs::parse_sequence_tile_config_with_reader(
            sr,
            TileParamsInput {
                frame_width: general.max_frame_width.get(),
                frame_height: general.max_frame_height.get(),
                uniform_sb_size: sb,
                sb_size: sb,
                is_bridge: false,
                seq_tier: general.seq_tier,
                seq_level_idx: general.seq_level_idx,
            },
            previous.map(|seq| &seq.tile),
        )?;
        let unimplemented_at = tile.unimplemented_at();
        let film_grain_params_present = sr.read_if(unimplemented_at.is_none(), |sr| {
            sr.read_flag("film_grain_params_present")
        })?;
        Ok(SequenceHeader {
            general,
            partition,
            segment,
            intra,
            inter,
            screen_content,
            transform_quant_entropy: tqe,
            filter,
            tile,
            film_grain_params_present,
            unimplemented_at,
        })
    })
}
pub(crate) fn parse_timing_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<TimingInfo> {
    use SequenceHeaderErrorKind as K;
    sr.in_struct("timing_info", Some("5.4.12"), |sr| {
        let num_units_in_display_tick =
            read_nonzero_seq_u32(sr, "num_units_in_display_tick", K::TimingDisplayTickZero)?;
        let time_scale = read_nonzero_seq_u32(sr, "time_scale", K::TimingTimeScaleZero)?;
        let equal_picture_interval = sr.read_flag("equal_picture_interval")?;
        let num_ticks_per_picture_minus_1 = if equal_picture_interval {
            Some(read_checked_seq_uvlc(
                sr,
                "num_ticks_per_picture_minus_1",
                u32::MAX - 1,
                K::TimingNumTicksOutOfRange,
            )?)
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
fn read_nonzero_seq_u32<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
    kind: SequenceHeaderErrorKind,
) -> Result<u32> {
    let pos = sr.pos();
    let value = sr.read_bits(name, 32)?;
    if value == 0 {
        return sr.fail_at(pos, Some(name), |o, b| invalid_sequence_header(o, b, kind));
    }
    Ok(value)
}
pub(crate) fn parse_sequence_decoder_model_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceDecoderModelInfo> {
    crate::headers::parse_decoder_model_info(
        sr,
        "seq_decoder_model_info",
        "5.4.13",
        [
            "decoder_buffer_delay",
            "encoder_buffer_delay",
            "low_delay_mode_flag",
        ],
    )
}
fn parse_cropping_window<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    max_frame_width: FrameWidth,
    max_frame_height: FrameHeight,
) -> Result<(bool, CroppingWindow)> {
    use SequenceHeaderErrorKind as K;
    if !sr.read_flag("seq_cropping_window_present_flag")? {
        sr.inferred_u64s(
            "!seq_cropping_window_present_flag",
            &[
                ("seq_cropping_win_left_offset", 0),
                ("seq_cropping_win_right_offset", 0),
                ("seq_cropping_win_top_offset", 0),
                ("seq_cropping_win_bottom_offset", 0),
            ],
        );
        return Ok((false, CroppingWindow::default()));
    }
    let (w, h) = (max_frame_width.minus_1(), max_frame_height.minus_1());
    Ok((
        true,
        CroppingWindow {
            left: read_checked_seq_uvlc(
                sr,
                "seq_cropping_win_left_offset",
                w,
                K::CropLeftOutOfRange,
            )?,
            right: read_checked_seq_uvlc(
                sr,
                "seq_cropping_win_right_offset",
                w,
                K::CropRightOutOfRange,
            )?,
            top: read_checked_seq_uvlc(sr, "seq_cropping_win_top_offset", h, K::CropTopOutOfRange)?,
            bottom: read_checked_seq_uvlc(
                sr,
                "seq_cropping_win_bottom_offset",
                h,
                K::CropBottomOutOfRange,
            )?,
        },
    ))
}
fn read_checked_seq_uvlc<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
    max: u32,
    kind: SequenceHeaderErrorKind,
) -> Result<u32> {
    sr.read_checked_uvlc(
        name,
        |v| (v <= max).then_some(v),
        |o, b| invalid_sequence_header(o, b, kind),
    )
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
mod proptests;
#[cfg(test)]
mod tests;
