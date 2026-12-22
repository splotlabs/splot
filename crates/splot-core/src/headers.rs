// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Typed AV2 sequence-, frame-, metadata-, and auxiliary-header models and parsers.

pub mod atlas_segment;
pub mod buffer_removal_timing;
pub mod content_interpretation;
pub mod film_grain;
pub mod frame;
pub mod layer_config_record;
pub mod metadata;
pub mod operating_point_set;
pub mod padding;
pub mod quantizer_matrix;
pub mod sequence;
pub mod tile_group;
pub use atlas_segment::{AtlasSegment, parse_atlas_segment};
pub use buffer_removal_timing::{
    BufferRemovalOpTiming, BufferRemovalTiming, parse_buffer_removal_timing,
};
pub use content_interpretation::{ContentInterpretation, parse_content_interpretation};
pub use film_grain::{
    FilmGrainModel, FilmGrainObu, FilmGrainScalingPoint, FilmGrainSlotUpdate, parse_film_grain,
};
pub use frame::{
    FrameHeaderCore, FrameHeaderParseInput, FrameHeaderParseStatus, FrameHeaderPrefix, FrameSize,
    FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState, parse_frame_header_core,
    parse_frame_header_core_observed, parse_frame_header_prefix,
};
pub use layer_config_record::{LayerConfigurationRecord, parse_layer_config_record};
pub use metadata::{
    BandUnits, BandingComponent, BandingHintsDetail, MetadataBandingHints,
    MetadataDecodedFrameHash, MetadataGroupObu, MetadataGroupUnit, MetadataHdrCll, MetadataHdrMdcv,
    MetadataIccProfile, MetadataItutT35, MetadataPayload, MetadataScanType, MetadataShortObu,
    MetadataTemporalPointInfo, MetadataTimecode, MetadataType, MetadataUnit, MetadataUnknownRaw,
    MetadataUserDataUnregistered, VaryingBandUnits, parse_metadata_group, parse_metadata_short,
};
pub use operating_point_set::{
    OperatingPointPayload, OperatingPointSet, OpsAggregateInfo, OpsColorInfo, OpsDecoderModelInfo,
    OpsMlayerInfo, OpsMlayerSource, OpsSeqProfileTierLevelInfo, OpsXlayerEntry,
    parse_operating_point_set,
};
pub use padding::{PaddingObu, parse_padding_obu};
pub use quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
    UserDefinedQmTransform, parse_quantizer_matrix,
};
pub use sequence::{SequenceHeader, SequenceHeaderGeneral};
pub use tile_group::{TileGroupHeaderPrefix, parse_tile_group_prefix};
pub_structs! {
    /// Aggregate profile/level/tier/interop metadata shared by LCR (§ 5.8.3) and OPS (§ 5.11.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(
        missing_docs,
        reason = "the fields are the `lcr_*` and `ops_*` syntax elements of §§ 5.8.3 and 5.11.1"
    )]
    pub struct AggregateInfo {
        pub config_idc: u8, pub aggregate_level_idx: u8,
        pub max_tier_flag: bool, pub max_interop: u8,
    }
    /// Decoder-model buffer delay metadata shared by sequence header (§ 5.4.13) and OPS (§ 5.11.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are the syntax elements of §§ 5.4.13 and 5.11.3")]
    pub struct DecoderModelInfo {
        pub decoder_buffer_delay: u32, pub encoder_buffer_delay: u32, pub low_delay_mode_flag: bool,
    }
}
pub(crate) struct RawSeqPtl {
    pub(crate) seq_profile_idc: sequence::ProfileIdc,
    pub(crate) level_idx: u8,
    pub(crate) tier_flag: bool,
    pub(crate) mlayer_count: u8,
    pub(crate) reserved_2bits: u8,
}
pub(crate) fn parse_aggregate_info_fields<O: crate::syntax::SyntaxObserver>(
    sr: &mut crate::syntax::SyntaxReader<'_, '_, O>,
    name: &'static str,
    sec: &'static str,
    f: [&'static str; 4],
) -> crate::error::Result<AggregateInfo> {
    sr.in_struct(name, Some(sec), |sr| {
        Ok(AggregateInfo {
            config_idc: sr.read_bits_u8(f[0], 6)?,
            aggregate_level_idx: sr.read_bits_u8(f[1], 5)?,
            max_tier_flag: sr.read_flag(f[2])?,
            max_interop: sr.read_bits_u8(f[3], 4)?,
        })
    })
}
pub(crate) fn parse_seq_ptl_fields<O: crate::syntax::SyntaxObserver>(
    sr: &mut crate::syntax::SyntaxReader<'_, '_, O>,
    name: &'static str,
    sec: &'static str,
    f: [&'static str; 5],
) -> crate::error::Result<RawSeqPtl> {
    sr.in_struct(name, Some(sec), |sr| {
        Ok(RawSeqPtl {
            seq_profile_idc: sequence::ProfileIdc::from_bits(sr.read_bits_u8(f[0], 5)?),
            level_idx: sr.read_bits_u8(f[1], 5)?,
            tier_flag: sr.read_flag(f[2])?,
            mlayer_count: sr.read_bits_u8(f[3], 3)?,
            reserved_2bits: sr.read_bits_u8(f[4], 2)?,
        })
    })
}
pub(crate) fn parse_decoder_model_info<O: crate::syntax::SyntaxObserver>(
    sr: &mut crate::syntax::SyntaxReader<'_, '_, O>,
    name: &'static str,
    sec: &'static str,
    f: [&'static str; 3],
) -> crate::error::Result<DecoderModelInfo> {
    sr.in_struct(name, Some(sec), |sr| {
        Ok(DecoderModelInfo {
            decoder_buffer_delay: sr.read_uvlc(f[0])?,
            encoder_buffer_delay: sr.read_uvlc(f[1])?,
            low_delay_mode_flag: sr.read_flag(f[2])?,
        })
    })
}
