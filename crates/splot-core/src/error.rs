// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Typed error model for `splot-core`.
//!
//! Library code never panics on malformed input; every failure is one of these
//! variants. Recognized-but-unmodeled functionality returns
//! [`Error::Unimplemented`] rather than `todo!()`/`unimplemented!()`.

use thiserror::Error;

use crate::span::{BitOffset, ByteOffset};

/// Specific ways a LEB128 value can violate AV2 § 4.11.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Leb128ErrorKind {
    /// The caller-supplied start byte offset overflowed `usize`.
    #[error("start offset overflows usize")]
    StartOffsetOverflow,
    /// The decoded value exceeded `(1 << 32) - 1`.
    #[error("value exceeds (1 << 32) - 1")]
    ValueOverflow,
    /// The continuation bit of the eighth byte was set.
    #[error("LEB128 uses more than 8 bytes (MSB of byte 7 is set)")]
    TooManyBytes,
}

/// Specific ways a `uvlc()` descriptor can violate AV2 § 4.11.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum UvlcErrorKind {
    /// `leadingZeros` reached 32 without a terminating one bit.
    #[error("leadingZeros must be less than 32")]
    LeadingZerosTooLarge,
}

/// Specific ways an `ns(n)` or subexp descriptor can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NsErrorKind {
    /// `ns(0)` was requested.
    #[error("n must be greater than 0")]
    ZeroDomain,
    /// A decoded subexp value exceeded the representable signed range.
    #[error("decoded subexp value does not fit in i64")]
    SubexpOverflow,
}

/// Specific ways an `rg(n)` descriptor can violate AV2 § 4.11.10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RgErrorKind {
    /// The unary prefix did not terminate within 32 bits.
    #[error("rg(n) prefix must terminate within 32 bits")]
    PrefixTooLong,
    /// The decoded value did not fit in `u32`.
    #[error("decoded value does not fit in u32")]
    ValueOverflow,
}

/// Specific ways an OBU header read can fail outside EOF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ObuHeaderErrorKind {
    /// The caller-supplied start byte offset overflowed `usize`.
    #[error("start offset overflows usize")]
    StartOffsetOverflow,
}

/// Specific ways `trailing_bits(nbBits)` can violate AV2 § 6.2.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TrailingBitsErrorKind {
    /// `trailing_bits` was asked to parse zero bits.
    #[error("nbBits must be greater than zero")]
    Empty,
    /// The required `trailing_one_bit` was not equal to `1`.
    #[error("trailing_one_bit must be equal to 1")]
    MissingOneBit,
    /// A `trailing_zero_bit` was not equal to `0`.
    #[error("trailing_zero_bit must be equal to 0")]
    ZeroBitNotZero,
}

/// Specific ways `byte_alignment()` can violate AV2 § 6.2.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ByteAlignmentErrorKind {
    /// A byte-alignment `zero_bit` was not equal to `0`.
    #[error("zero_bit must be equal to 0")]
    ZeroBitNotZero,
}

/// Specific locally decidable `sequence_header_obu()` violations from AV2 § 6.4.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SequenceHeaderErrorKind {
    /// `seq_header_id` is not less than `MAX_SEQ_NUM`.
    #[error("seq_header_id must be less than MAX_SEQ_NUM")]
    SeqHeaderIdOutOfRange,
    /// `chroma_format_idc` is not in Table 6.2.
    #[error("chroma_format_idc must be less than or equal to 3")]
    ChromaFormatOutOfRange,
    /// `bit_depth_idc` is not in Table 6.3.
    #[error("bit_depth_idc must be less than or equal to 1")]
    BitDepthOutOfRange,
    /// `seq_max_mlayer_cnt_minus_1` is greater than `max_mlayer_id`.
    #[error("seq_max_mlayer_cnt_minus_1 must be less than or equal to max_mlayer_id")]
    SeqMaxMlayerCountOutOfRange,
    /// `seq_cropping_win_left_offset` is greater than `max_frame_width_minus_1`.
    #[error("seq_cropping_win_left_offset must be less than or equal to max_frame_width_minus_1")]
    CropLeftOutOfRange,
    /// `seq_cropping_win_right_offset` is greater than `max_frame_width_minus_1`.
    #[error("seq_cropping_win_right_offset must be less than or equal to max_frame_width_minus_1")]
    CropRightOutOfRange,
    /// `seq_cropping_win_top_offset` is greater than `max_frame_height_minus_1`.
    #[error("seq_cropping_win_top_offset must be less than or equal to max_frame_height_minus_1")]
    CropTopOutOfRange,
    /// `seq_cropping_win_bottom_offset` is greater than `max_frame_height_minus_1`.
    #[error(
        "seq_cropping_win_bottom_offset must be less than or equal to max_frame_height_minus_1"
    )]
    CropBottomOutOfRange,
    /// `num_units_in_decoding_tick` is zero.
    #[error("num_units_in_decoding_tick must be greater than 0")]
    TimingNumUnitsZero,
    /// `num_units_in_display_tick` is zero (AV2 § 6.4.12).
    #[error("num_units_in_display_tick must be greater than 0")]
    TimingDisplayTickZero,
    /// `time_scale` is zero (AV2 § 6.4.12).
    #[error("time_scale must be greater than 0")]
    TimingTimeScaleZero,
    /// `num_ticks_per_picture_minus_1` exceeds `(1 << 32) - 2` (AV2 § 6.4.12).
    #[error("num_ticks_per_picture_minus_1 must not exceed (1 << 32) - 2")]
    TimingNumTicksOutOfRange,
}

/// Specific structural violations of `layer_config_record_obu()` (AV2 § 5.8 / § 6.8)
/// that prevent further parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LayerConfigRecordErrorKind {
    /// The bits parsed for `lcr_global_payload(n, sz)` exceeded the declared
    /// `sz * 8` payload bits (AV2 § 5.8.5: `RemainingLcrPayloadBits` would be
    /// negative).
    #[error("lcr_global_payload parsed content exceeds the declared lcr_data_size * 8 bits")]
    PayloadSizeOverflow,
}

/// Specific structural violations of `atlas_segment_info_obu()` (AV2 § 5.9 / § 6.9)
/// that prevent further parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AtlasSegmentErrorKind {
    /// `ats_atlas_segment_mode_idc` is greater than 4 (AV2 § 6.9, Table 6.11): no
    /// per-mode syntax is defined, so parsing cannot continue.
    #[error("ats_atlas_segment_mode_idc must be less than or equal to 4")]
    ModeOutOfRange,
    /// Multistream modes require global scope (AV2 § 6.9).
    #[error("Multistream atlas modes require obu_xlayer_id equal to GLOBAL_XLAYER_ID")]
    MultistreamRequiresGlobalXlayer,
    /// The atlas names the same input stream more than once (AV2 § 6.9.4 / § 6.9.6).
    #[error("Each atlas input stream ID must be unique")]
    DuplicateInputStreamId,
    /// A region-grid dimension (`ats_num_region_columns_minus_1` /
    /// `ats_num_region_rows_minus_1`) reaches `MAX_ATLAS_COLS` / `MAX_ATLAS_ROWS`
    /// (AV2 § 6.9.3.1), which would drive an out-of-range loop.
    #[error("atlas region columns/rows must be less than MAX_ATLAS_COLS / MAX_ATLAS_ROWS")]
    RegionDimensionOutOfRange,
    /// A segment count (`numSegments` / `ats_num_atlas_segments_minus_1` /
    /// `ats_msi_num_atlas_segments_minus_1`) reaches `MAX_NUM_ATLAS_SEGMENTS`
    /// (AV2 § 6.9.6), which would drive an out-of-range loop.
    #[error("atlas segment count must be less than or equal to MAX_NUM_ATLAS_SEGMENTS")]
    SegmentCountOutOfRange,
}

/// Specific structural violations of `padding_obu()` (AV2 § 5.16 / § 6.15) that
/// prevent further parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PaddingErrorKind {
    /// A non-empty padding payload is entirely zero. AV2 § 5.16 / § 6.15 require at
    /// least one non-zero byte (the `trailing_bits()` byte) when any payload is present.
    #[error("a non-empty padding OBU payload must contain at least one non-zero byte")]
    AllZeroPayload,
    /// The bytes from the last non-zero payload byte through the payload end are not a
    /// valid `trailing_bits()` pattern (AV2 § 5.2.3 / § 6.2.3).
    #[error("padding OBU trailing_bits() must start with trailing_one_bit followed by zeros")]
    InvalidTrailingBits,
}

/// Locally decidable violations of AV2 § 6.17.9 global-motion state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum GlobalMotionErrorKind {
    /// `NumTotalRefs` exceeds `REFS_PER_FRAME` or the supplied map length.
    #[error("global-motion reference count must fit REFS_PER_FRAME and ref_frame_idx")]
    ReferenceCountOutOfRange,
    /// A logical reference maps outside the modeled reference-frame buffer.
    #[error("global-motion reference slot must exist in the modeled reference state")]
    ReferenceSlotOutOfRange,
    /// `our_ref != NumTotalRefs` selected a restricted reference (§ 6.17.9.1).
    #[error("OrderHints[our_ref] must not equal RESTRICTED_OH")]
    OurReferenceRestricted,
    /// The selected saved `their_ref` is restricted (§ 6.17.9.1).
    #[error("SavedOrderHints[refIdx][their_ref] must not equal RESTRICTED_OH")]
    SavedReferenceRestricted,
    /// An order hint does not fit the signed AV2 derivation domain.
    #[error("global-motion order hints must fit the AV2 signed derivation domain")]
    OrderHintOutOfRange,
}

/// Specific caller-supplied CDF row violations for AV2 § 8.2.6 symbol decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SymbolCdfErrorKind {
    /// The row length is not `N + 1` for a supported `N` in `2..=8`.
    #[error("CDF length {len} is not supported; expected 3..=9")]
    UnsupportedLength {
        /// Actual row length.
        len: usize,
    },
    /// A cumulative probability entry is outside the supported AV2 coding range.
    #[error("CDF cumulative entry {index} has value {value}, expected 1..=32767")]
    ProbabilityOutOfRange {
        /// Offending CDF index.
        index: u16,
        /// Offending value.
        value: i32,
    },
    /// A cumulative probability entry is smaller than its predecessor. AV2
    /// § 8.2.6 adaptation can drive adjacent entries equal, so equal adjacent
    /// entries are accepted and only a strict decrease is rejected.
    #[error("CDF cumulative entry {index} must not be less than entry {previous_index}")]
    DecreasingCumulative {
        /// Previous cumulative CDF index.
        previous_index: u16,
        /// Offending CDF index.
        index: u16,
    },
    /// The rate index of `cdf[N - 1]` is not a valid `Para_Adjustment_List` row.
    #[error("CDF adaptation-rate entry {index} has value {value}, expected 0..=124")]
    AdaptationRateOutOfRange {
        /// Offending CDF index.
        index: u16,
        /// Offending value.
        value: i32,
    },
    /// The use count of `cdf[N - 1]` is not in the AV2 capped range `0..=32`.
    #[error("CDF use-count entry {index} has value {value}, expected 0..=32")]
    CountOutOfRange {
        /// Offending CDF index.
        index: u16,
        /// Offending value.
        value: i32,
    },
}

/// Specific symbol decoder state violations for AV2 § 8.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SymbolDecoderErrorKind {
    /// The tile payload size cannot be represented by the signed `SymbolMaxBits` state.
    #[error("tile payload of {bytes} byte(s) is too large for SymbolMaxBits")]
    PayloadTooLarge {
        /// Payload length in bytes.
        bytes: usize,
    },
    /// `read_literal(n)` was asked to return more than 32 bits.
    #[error("read_literal({requested}) exceeds the {max}-bit return width")]
    LiteralWidthTooLarge {
        /// Requested literal width.
        requested: u32,
        /// Maximum literal width returned as a `u32`.
        max: u32,
    },
    /// `exit_symbol()` was invoked when `SymbolMaxBits < -14`.
    #[error("SymbolMaxBits is {symbol_max_bits}, but exit_symbol() requires at least -14")]
    SymbolMaxBitsTooSmall {
        /// Current signed `SymbolMaxBits` value.
        symbol_max_bits: i64,
    },
    /// The arithmetic interval collapsed before renormalization.
    #[error("symbol arithmetic interval collapsed")]
    InvalidArithmeticRange,
    /// The computed trailing bit position was outside the bounded tile payload.
    #[error("trailingBitPosition {bit_position} is outside the tile payload")]
    TrailingBitOutOfRange {
        /// Relative bit position inside the tile payload.
        bit_position: u64,
    },
    /// The computed padding end position was outside the bounded tile payload.
    #[error("paddingEndPosition {bit_position} is outside the tile payload")]
    PaddingEndOutOfRange {
        /// Relative bit position inside the tile payload.
        bit_position: u64,
    },
    /// `paddingEndPosition` was not byte-aligned.
    #[error("paddingEndPosition {bit_position} is not byte-aligned")]
    PaddingEndNotByteAligned {
        /// Relative bit position inside the tile payload.
        bit_position: u64,
    },
    /// The required `exit_symbol()` trailing bit was not equal to `1`.
    #[error("exit_symbol() trailing bit must be equal to 1")]
    MissingTrailingOneBit,
    /// An `exit_symbol()` padding bit after the trailing one was not equal to `0`.
    #[error("exit_symbol() padding bits after the trailing bit must be zero")]
    NonZeroPaddingBit,
}

/// Specific conformance violations of `tile_params()` (AV2 § 6.17.7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TileParamsErrorKind {
    /// `TileCols` exceeds `MAX_TILE_COLS`.
    #[error("TileCols must be less than or equal to MAX_TILE_COLS")]
    TileColsOutOfRange,
    /// `TileRows` exceeds `MAX_TILE_ROWS`.
    #[error("TileRows must be less than or equal to MAX_TILE_ROWS")]
    TileRowsOutOfRange,
}

/// Specific structural violations of the metadata OBUs (AV2 § 5.17 / § 6.16) that
/// prevent further parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MetadataErrorKind {
    /// A metadata unit's declared payload size is too small to hold the parsed content:
    /// either `obuPayloadSize - 2 - Leb128Bytes` underflows for a short OBU (§ 5.17.2),
    /// or the child syntax would read past `metadataPayloadSize` so
    /// `remainingMuPayloadBits` would be negative (§ 6.16.1).
    #[error("metadata unit payload size is too small for the parsed content")]
    UnitPayloadUnderflow,
    /// `metadata_unit_cnt_minus_1` is not less than 16383 (AV2 § 6.16.3).
    #[error("metadata_unit_cnt_minus_1 must be less than 16383")]
    GroupUnitCountTooLarge,
    /// A metadata group unit's `headerRemainingBytes` would go negative: `muh_header_size`
    /// does not account for `Leb128Bytes`, the fixed header fields, and the layer maps
    /// (AV2 § 5.17.3 / § 6.16.3).
    #[error("muh_header_size is too small for the metadata unit header fields")]
    GroupHeaderUnderflow,
}

/// Errors produced while parsing AV2 bitstreams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum Error {
    /// A feature defined by the AV2 spec is recognized but not yet modeled.
    #[error("unimplemented AV2 feature: {feature}")]
    Unimplemented {
        /// Short, stable name of the missing feature.
        feature: &'static str,
    },

    /// A bit-read requested more bits than the reader supports for the target.
    #[error("cannot read {requested} bits (maximum is {max})")]
    BitWidthTooLarge {
        /// Number of bits requested.
        requested: u32,
        /// Maximum number of bits supported for this read.
        max: u32,
    },

    /// The input ended before a complete syntax element could be read.
    #[error("unexpected end of input at byte {offset}: needed {needed} more byte(s)")]
    UnexpectedEof {
        /// Offset at which more data was required.
        offset: ByteOffset,
        /// Number of additional bytes required.
        needed: usize,
    },

    /// A LEB128 value violated AV2 § 4.11.6.
    #[error("invalid LEB128 at byte {offset}: {kind}")]
    InvalidLeb128 {
        /// Offset of the start of the LEB128 value.
        offset: ByteOffset,
        /// Specific LEB128 violation.
        kind: Leb128ErrorKind,
    },

    /// A `uvlc()` descriptor violated AV2 § 4.11.3.
    #[error("invalid uvlc() at byte {offset}.{bit_offset}: {kind}")]
    InvalidUvlc {
        /// Offset of the offending bit.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidUvlc::offset`].
        bit_offset: BitOffset,
        /// Specific `uvlc()` violation.
        kind: UvlcErrorKind,
    },

    /// An `ns(n)` descriptor was requested with an invalid parameter.
    #[error("invalid ns(n) at byte {offset}.{bit_offset}: {kind}")]
    InvalidNs {
        /// Offset of the descriptor request.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidNs::offset`].
        bit_offset: BitOffset,
        /// Specific `ns(n)` violation.
        kind: NsErrorKind,
    },

    /// An `rg(n)` descriptor violated AV2 § 4.11.10 (it must never return a value
    /// less than 0, i.e. its unary prefix must terminate within 32 bits).
    #[error("invalid rg(n) at byte {offset}.{bit_offset}: {kind}")]
    InvalidRg {
        /// Offset of the start of the descriptor.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidRg::offset`].
        bit_offset: BitOffset,
        /// Specific `rg(n)` violation.
        kind: RgErrorKind,
    },

    /// A `quantizer_matrix_obu()` / `user_defined_qm()` value violated AV2 § 5.13 /
    /// § 6.4.11 (for example a `quant_delta` outside the conformant `-128..=127`
    /// range).
    #[error(
        "invalid quantizer matrix at byte {offset}.{bit_offset}: quant_delta {quant_delta} must be in -128..=127"
    )]
    InvalidQuantizerMatrix {
        /// Offset of the offending value.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidQuantizerMatrix::offset`].
        bit_offset: BitOffset,
        /// Out-of-range `quant_delta` value.
        quant_delta: i32,
    },

    /// An OBU header violated AV2 § 5.2.2.
    #[error("invalid OBU header at byte {offset}: {kind}")]
    InvalidObuHeader {
        /// Offset of the start of the OBU header.
        offset: ByteOffset,
        /// Specific OBU-header violation.
        kind: ObuHeaderErrorKind,
    },

    /// `trailing_bits(nbBits)` violated AV2 § 6.2.3.
    #[error("invalid trailing_bits() at byte {offset}.{bit_offset}: {kind}")]
    InvalidTrailingBits {
        /// Offset of the offending bit.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidTrailingBits::offset`].
        bit_offset: BitOffset,
        /// Specific trailing-bits violation.
        kind: TrailingBitsErrorKind,
    },

    /// `byte_alignment()` violated AV2 § 6.2.4.
    #[error("invalid byte_alignment() at byte {offset}.{bit_offset}: {kind}")]
    InvalidByteAlignment {
        /// Offset of the offending bit.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidByteAlignment::offset`].
        bit_offset: BitOffset,
        /// Specific byte-alignment violation.
        kind: ByteAlignmentErrorKind,
    },

    /// `sequence_header_obu()` violated AV2 § 6.4.1.
    #[error("invalid sequence_header_obu() at byte {offset}.{bit_offset}: {kind}")]
    InvalidSequenceHeader {
        /// Offset of the offending syntax element.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidSequenceHeader::offset`].
        bit_offset: BitOffset,
        /// Specific sequence-header violation.
        kind: SequenceHeaderErrorKind,
    },

    /// `tile_params()` violated the tile-count limits in AV2 § 6.17.7.2.
    #[error("invalid tile_params() at byte {offset}.{bit_offset}: {kind}")]
    InvalidTileParams {
        /// Offset at which the derived tile count exceeded its conformance limit.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidTileParams::offset`].
        bit_offset: BitOffset,
        /// Specific tile-parameter violation.
        kind: TileParamsErrorKind,
    },

    /// `global_motion_params()` violated AV2 § 6.17.9.
    #[error("invalid global_motion_params() at byte {offset}.{bit_offset}: {kind}")]
    InvalidGlobalMotion {
        /// Offset of the offending syntax element or derived state.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidGlobalMotion::offset`].
        bit_offset: BitOffset,
        /// Specific global-motion violation.
        kind: GlobalMotionErrorKind,
    },

    /// A declared OBU size was structurally invalid (for example, zero).
    #[error("OBU size out of range at byte {offset}: {size}")]
    ObuSizeOutOfRange {
        /// Offset of the OBU length prefix.
        offset: ByteOffset,
        /// The offending declared size.
        size: u64,
    },

    /// `obu_extension_flag` was non-zero, violating AV2 § 6.2.1.
    #[error(
        "invalid obu_extension_flag at byte {offset}.{bit_offset}: must be 0 in this specification version (§ 6.2.1)"
    )]
    InvalidObuExtension {
        /// Offset of the `obu_extension_flag` bit.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidObuExtension::offset`].
        bit_offset: BitOffset,
    },

    /// A declared OBU payload extends beyond the available input.
    #[error(
        "OBU payload out of range at byte {offset}: size {size} exceeds {remaining} remaining byte(s)"
    )]
    ObuPayloadOutOfRange {
        /// Offset of the OBU (its header).
        offset: ByteOffset,
        /// Declared OBU size in bytes.
        size: u32,
        /// Bytes actually remaining in the input.
        remaining: usize,
    },

    /// `layer_config_record_obu()` violated AV2 § 5.8 / § 6.8 in a way that prevents
    /// further parsing.
    #[error("invalid layer_config_record_obu() at byte {offset}.{bit_offset}: {kind}")]
    InvalidLayerConfigRecord {
        /// Offset of the offending syntax element.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidLayerConfigRecord::offset`].
        bit_offset: BitOffset,
        /// Specific layer-config-record violation.
        kind: LayerConfigRecordErrorKind,
    },

    /// `atlas_segment_info_obu()` violated AV2 § 5.9 / § 6.9 in a way that prevents
    /// further parsing.
    #[error("invalid atlas_segment_info_obu() at byte {offset}.{bit_offset}: {kind}")]
    InvalidAtlasSegment {
        /// Offset of the offending syntax element.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidAtlasSegment::offset`].
        bit_offset: BitOffset,
        /// Specific atlas-segment violation.
        kind: AtlasSegmentErrorKind,
    },

    /// `padding_obu()` violated AV2 § 5.16 / § 6.15 in a way that prevents further
    /// parsing.
    #[error("invalid padding_obu() at byte {offset}.{bit_offset}: {kind}")]
    InvalidPadding {
        /// Offset of the offending syntax element.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidPadding::offset`].
        bit_offset: BitOffset,
        /// Specific padding violation.
        kind: PaddingErrorKind,
    },

    /// A metadata OBU (`metadata_short_obu()` / `metadata_group_obu()`) violated AV2
    /// § 5.17 / § 6.16 in a way that prevents further parsing.
    #[error("invalid metadata OBU at byte {offset}.{bit_offset}: {kind}")]
    InvalidMetadata {
        /// Offset of the offending syntax element.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidMetadata::offset`].
        bit_offset: BitOffset,
        /// Specific metadata violation.
        kind: MetadataErrorKind,
    },

    /// A caller-supplied CDF row violated the constraints enforced before AV2 § 8.2.6.
    #[error("invalid symbol CDF at byte {offset}.{bit_offset}: {kind}")]
    InvalidSymbolCdf {
        /// Offset of the symbol decoder when the row was rejected.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidSymbolCdf::offset`].
        bit_offset: BitOffset,
        /// Specific CDF-row violation.
        kind: SymbolCdfErrorKind,
    },

    /// The AV2 § 8.2 symbol decoder reached a malformed or unsupported local state.
    #[error("invalid symbol decoder state at byte {offset}.{bit_offset}: {kind}")]
    InvalidSymbolDecoderState {
        /// Offset of the offending bit or decoder state.
        offset: ByteOffset,
        /// Bit offset within [`Self::InvalidSymbolDecoderState::offset`].
        bit_offset: BitOffset,
        /// Specific symbol-decoder violation.
        kind: SymbolDecoderErrorKind,
    },
}

impl Error {
    /// Returns the byte offset associated with this error, if any.
    #[must_use]
    pub const fn byte_offset(&self) -> Option<ByteOffset> {
        match self {
            Self::UnexpectedEof { offset, .. }
            | Self::InvalidLeb128 { offset, .. }
            | Self::InvalidUvlc { offset, .. }
            | Self::InvalidNs { offset, .. }
            | Self::InvalidRg { offset, .. }
            | Self::InvalidQuantizerMatrix { offset, .. }
            | Self::InvalidObuHeader { offset, .. }
            | Self::InvalidTrailingBits { offset, .. }
            | Self::InvalidByteAlignment { offset, .. }
            | Self::InvalidSequenceHeader { offset, .. }
            | Self::InvalidTileParams { offset, .. }
            | Self::InvalidGlobalMotion { offset, .. }
            | Self::ObuSizeOutOfRange { offset, .. }
            | Self::InvalidObuExtension { offset, .. }
            | Self::ObuPayloadOutOfRange { offset, .. }
            | Self::InvalidLayerConfigRecord { offset, .. }
            | Self::InvalidAtlasSegment { offset, .. }
            | Self::InvalidPadding { offset, .. }
            | Self::InvalidMetadata { offset, .. }
            | Self::InvalidSymbolCdf { offset, .. }
            | Self::InvalidSymbolDecoderState { offset, .. } => Some(*offset),
            Self::Unimplemented { .. } | Self::BitWidthTooLarge { .. } => None,
        }
    }

    /// Returns the bit offset within [`Self::byte_offset`] associated with this error, if any.
    #[must_use]
    pub const fn bit_offset(&self) -> Option<BitOffset> {
        match self {
            Self::InvalidUvlc { bit_offset, .. }
            | Self::InvalidNs { bit_offset, .. }
            | Self::InvalidRg { bit_offset, .. }
            | Self::InvalidQuantizerMatrix { bit_offset, .. }
            | Self::InvalidTrailingBits { bit_offset, .. }
            | Self::InvalidByteAlignment { bit_offset, .. }
            | Self::InvalidSequenceHeader { bit_offset, .. }
            | Self::InvalidTileParams { bit_offset, .. }
            | Self::InvalidGlobalMotion { bit_offset, .. }
            | Self::InvalidObuExtension { bit_offset, .. }
            | Self::InvalidLayerConfigRecord { bit_offset, .. }
            | Self::InvalidAtlasSegment { bit_offset, .. }
            | Self::InvalidPadding { bit_offset, .. }
            | Self::InvalidMetadata { bit_offset, .. }
            | Self::InvalidSymbolCdf { bit_offset, .. }
            | Self::InvalidSymbolDecoderState { bit_offset, .. } => Some(*bit_offset),
            Self::Unimplemented { .. }
            | Self::BitWidthTooLarge { .. }
            | Self::UnexpectedEof { .. }
            | Self::InvalidLeb128 { .. }
            | Self::InvalidObuHeader { .. }
            | Self::ObuSizeOutOfRange { .. }
            | Self::ObuPayloadOutOfRange { .. } => None,
        }
    }
}

/// Convenience alias for results produced by `splot-core`.
pub type Result<T> = core::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn core_error_stays_compact() {
        assert!(
            core::mem::size_of::<Error>() <= 32,
            "splot_core::Error grew to {} bytes",
            core::mem::size_of::<Error>()
        );
    }
}
