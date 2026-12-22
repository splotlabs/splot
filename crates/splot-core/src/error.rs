// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Typed error model for `splot-core`.

use crate::span::{BitOffset, ByteOffset};
use thiserror::Error;
error_enums! {
    /// Specific ways a LEB128 value can violate AV2 § 4.11.6.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum Leb128ErrorKind {
        #[error("start offset overflows usize")] StartOffsetOverflow,
        #[error("value exceeds (1 << 32) - 1")] ValueOverflow,
        #[error("LEB128 uses more than 8 bytes (MSB of byte 7 is set)")] TooManyBytes,
    }
    /// Specific ways an `ns(n)` or subexp descriptor can fail.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum NsErrorKind {
        #[error("n must be greater than 0")] ZeroDomain,
        #[error("decoded subexp value does not fit in i64")] SubexpOverflow,
    }
    /// Specific ways an `rg(n)` descriptor can violate AV2 § 4.11.10.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum RgErrorKind {
        #[error("rg(n) prefix must terminate within 32 bits")] PrefixTooLong,
        #[error("decoded value does not fit in u32")] ValueOverflow,
    }
    /// Specific ways `trailing_bits(nbBits)` can violate AV2 § 6.2.3.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum TrailingBitsErrorKind {
        #[error("nbBits must be greater than zero")] Empty,
        #[error("trailing_one_bit must be equal to 1")] MissingOneBit,
        #[error("trailing_zero_bit must be equal to 0")] ZeroBitNotZero,
    }
    /// Specific ways `byte_alignment()` can violate AV2 § 6.2.4.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum ByteAlignmentErrorKind {
        #[error("zero_bit must be equal to 0")] ZeroBitNotZero,
    }
    /// Specific locally decidable `sequence_header_obu()` violations (AV2 § 6.4.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum SequenceHeaderErrorKind {
        #[error("seq_header_id must be less than MAX_SEQ_NUM")] SeqHeaderIdOutOfRange,
        #[error("chroma_format_idc must be less than or equal to 3")] ChromaFormatOutOfRange,
        #[error("bit_depth_idc must be less than or equal to 1")] BitDepthOutOfRange,
        #[error("seq_max_mlayer_cnt_minus_1 must be less than or equal to max_mlayer_id")] SeqMaxMlayerCountOutOfRange,
        #[error("seq_cropping_win_left_offset must be less than or equal to max_frame_width_minus_1")] CropLeftOutOfRange,
        #[error("seq_cropping_win_right_offset must be less than or equal to max_frame_width_minus_1")] CropRightOutOfRange,
        #[error("seq_cropping_win_top_offset must be less than or equal to max_frame_height_minus_1")] CropTopOutOfRange,
        #[error("seq_cropping_win_bottom_offset must be less than or equal to max_frame_height_minus_1")] CropBottomOutOfRange,
        #[error("num_units_in_decoding_tick must be greater than 0")] TimingNumUnitsZero,
        #[error("num_units_in_display_tick must be greater than 0")] TimingDisplayTickZero,
        #[error("time_scale must be greater than 0")] TimingTimeScaleZero,
        #[error("num_ticks_per_picture_minus_1 must not exceed (1 << 32) - 2")] TimingNumTicksOutOfRange,
    }
    /// Structural violations of `layer_config_record_obu()` (AV2 § 5.8 / § 6.8).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum LayerConfigRecordErrorKind {
        #[error("lcr_global_payload parsed content exceeds the declared lcr_data_size * 8 bits")] PayloadSizeOverflow,
    }
    /// Structural violations of `atlas_segment_info_obu()` (AV2 § 5.9 / § 6.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum AtlasSegmentErrorKind {
        #[error("ats_atlas_segment_mode_idc must be less than or equal to 4")] ModeOutOfRange,
        #[error("Multistream atlas modes require obu_xlayer_id equal to GLOBAL_XLAYER_ID")] MultistreamRequiresGlobalXlayer,
        #[error("Each atlas input stream ID must be unique")] DuplicateInputStreamId,
        #[error("atlas region columns/rows must be less than MAX_ATLAS_COLS / MAX_ATLAS_ROWS")] RegionDimensionOutOfRange,
        #[error("atlas segment count must be less than or equal to MAX_NUM_ATLAS_SEGMENTS")] SegmentCountOutOfRange,
    }
    /// Structural violations of `padding_obu()` (AV2 § 5.16 / § 6.15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum PaddingErrorKind {
        #[error("a non-empty padding OBU payload must contain at least one non-zero byte")] AllZeroPayload,
        #[error("padding OBU trailing_bits() must start with trailing_one_bit followed by zeros")] InvalidTrailingBits,
    }
    /// Locally decidable violations of AV2 § 6.17.9 global-motion state.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum GlobalMotionErrorKind {
        #[error("global-motion reference count must fit REFS_PER_FRAME and ref_frame_idx")] ReferenceCountOutOfRange,
        #[error("global-motion reference slot must exist in the modeled reference state")] ReferenceSlotOutOfRange,
        #[error("OrderHints[our_ref] must not equal RESTRICTED_OH")] OurReferenceRestricted,
        #[error("SavedOrderHints[refIdx][their_ref] must not equal RESTRICTED_OH")] SavedReferenceRestricted,
        #[error("global-motion order hints must fit the AV2 signed derivation domain")] OrderHintOutOfRange,
    }
    /// Caller-supplied CDF row violations for AV2 § 8.2.6 symbol decoding.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum SymbolCdfErrorKind {
        #[error("CDF length {len} is not supported; expected 3..=9")] UnsupportedLength { len: usize },
        #[error("CDF cumulative entry {index} has value {value}, expected 1..=32767")] ProbabilityOutOfRange { index: u16, value: i32 },
        #[error("CDF cumulative entry {index} must not be less than entry {previous_index}")] DecreasingCumulative { previous_index: u16, index: u16 },
        #[error("CDF adaptation-rate entry {index} has value {value}, expected 0..=124")] AdaptationRateOutOfRange { index: u16, value: i32 },
        #[error("CDF use-count entry {index} has value {value}, expected 0..=32")] CountOutOfRange { index: u16, value: i32 },
    }
    /// Symbol decoder state violations for AV2 § 8.2.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum SymbolDecoderErrorKind {
        #[error("tile payload of {bytes} byte(s) is too large for SymbolMaxBits")] PayloadTooLarge { bytes: usize },
        #[error("read_literal({requested}) exceeds the {max}-bit return width")] LiteralWidthTooLarge { requested: u32, max: u32 },
        #[error("SymbolMaxBits is {symbol_max_bits}, but exit_symbol() requires at least -14")] SymbolMaxBitsTooSmall { symbol_max_bits: i64 },
        #[error("symbol arithmetic interval collapsed")] InvalidArithmeticRange,
        #[error("trailingBitPosition {bit_position} is outside the tile payload")] TrailingBitOutOfRange { bit_position: u64 },
        #[error("paddingEndPosition {bit_position} is outside the tile payload")] PaddingEndOutOfRange { bit_position: u64 },
        #[error("paddingEndPosition {bit_position} is not byte-aligned")] PaddingEndNotByteAligned { bit_position: u64 },
        #[error("exit_symbol() trailing bit must be equal to 1")] MissingTrailingOneBit,
        #[error("exit_symbol() padding bits after the trailing bit must be zero")] NonZeroPaddingBit,
    }
    /// Conformance violations of `tile_params()` (AV2 § 6.17.7.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum TileParamsErrorKind {
        #[error("TileCols must be less than or equal to MAX_TILE_COLS")] TileColsOutOfRange,
        #[error("TileRows must be less than or equal to MAX_TILE_ROWS")] TileRowsOutOfRange,
    }
    /// Structural violations of metadata OBUs (AV2 § 5.17 / § 6.16).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum MetadataErrorKind {
        #[error("metadata unit payload size is too small for the parsed content")] UnitPayloadUnderflow,
        #[error("metadata_unit_cnt_minus_1 must be less than 16383")] GroupUnitCountTooLarge,
        #[error("muh_header_size is too small for the metadata unit header fields")] GroupHeaderUnderflow,
    }
    /// Errors produced while parsing AV2 bitstreams.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum Error {
        #[error("unimplemented AV2 feature: {feature}")] Unimplemented { feature: &'static str },
        #[error("cannot read {requested} bits (maximum is {max})")] BitWidthTooLarge { requested: u32, max: u32 },
        #[error("unexpected end of input at byte {offset}: needed {needed} more byte(s)")] UnexpectedEof { offset: ByteOffset, needed: usize },
        #[error("invalid LEB128 at byte {offset}: {kind}")] InvalidLeb128 { offset: ByteOffset, kind: Leb128ErrorKind },
        #[error("invalid uvlc() at byte {offset}.{bit_offset}: leadingZeros must be less than 32")] InvalidUvlc { offset: ByteOffset, bit_offset: BitOffset },
        #[error("invalid ns(n) at byte {offset}.{bit_offset}: {kind}")] InvalidNs { offset: ByteOffset, bit_offset: BitOffset, kind: NsErrorKind },
        #[error("invalid rg(n) at byte {offset}.{bit_offset}: {kind}")] InvalidRg { offset: ByteOffset, bit_offset: BitOffset, kind: RgErrorKind },
        #[error("invalid quantizer matrix at byte {offset}.{bit_offset}: quant_delta {quant_delta} must be in -128..=127")] InvalidQuantizerMatrix { offset: ByteOffset, bit_offset: BitOffset, quant_delta: i32 },
        #[error("invalid qm_index at byte {offset}.{bit_offset}: {qm_index} must be less than or equal to pic_qm_num_minus_1 ({pic_qm_num_minus_1})")] InvalidQmIndex { offset: ByteOffset, bit_offset: BitOffset, qm_index: u8, pic_qm_num_minus_1: u8 },
        #[error("invalid OBU header at byte {offset}: start offset overflows usize")] InvalidObuHeader { offset: ByteOffset },
        #[error("invalid trailing_bits() at byte {offset}.{bit_offset}: {kind}")] InvalidTrailingBits { offset: ByteOffset, bit_offset: BitOffset, kind: TrailingBitsErrorKind },
        #[error("invalid byte_alignment() at byte {offset}.{bit_offset}: {kind}")] InvalidByteAlignment { offset: ByteOffset, bit_offset: BitOffset, kind: ByteAlignmentErrorKind },
        #[error("invalid sequence_header_obu() at byte {offset}.{bit_offset}: {kind}")] InvalidSequenceHeader { offset: ByteOffset, bit_offset: BitOffset, kind: SequenceHeaderErrorKind },
        #[error("invalid tile_params() at byte {offset}.{bit_offset}: {kind}")] InvalidTileParams { offset: ByteOffset, bit_offset: BitOffset, kind: TileParamsErrorKind },
        #[error("invalid global_motion_params() at byte {offset}.{bit_offset}: {kind}")] InvalidGlobalMotion { offset: ByteOffset, bit_offset: BitOffset, kind: GlobalMotionErrorKind },
        #[error("OBU size out of range at byte {offset}: {size}")] ObuSizeOutOfRange { offset: ByteOffset, size: u64 },
        #[error("invalid obu_extension_flag at byte {offset}.{bit_offset}: must be 0 in this specification version (§ 6.2.1)")] InvalidObuExtension { offset: ByteOffset, bit_offset: BitOffset },
        #[error("OBU payload out of range at byte {offset}: size {size} exceeds {remaining} remaining byte(s)")] ObuPayloadOutOfRange { offset: ByteOffset, size: u32, remaining: usize },
        #[error("invalid layer_config_record_obu() at byte {offset}.{bit_offset}: {kind}")] InvalidLayerConfigRecord { offset: ByteOffset, bit_offset: BitOffset, kind: LayerConfigRecordErrorKind },
        #[error("invalid atlas_segment_info_obu() at byte {offset}.{bit_offset}: {kind}")] InvalidAtlasSegment { offset: ByteOffset, bit_offset: BitOffset, kind: AtlasSegmentErrorKind },
        #[error("invalid padding_obu() at byte {offset}.{bit_offset}: {kind}")] InvalidPadding { offset: ByteOffset, bit_offset: BitOffset, kind: PaddingErrorKind },
        #[error("invalid metadata OBU at byte {offset}.{bit_offset}: {kind}")] InvalidMetadata { offset: ByteOffset, bit_offset: BitOffset, kind: MetadataErrorKind },
        #[error("invalid symbol CDF at byte {offset}.{bit_offset}: {kind}")] InvalidSymbolCdf { offset: ByteOffset, bit_offset: BitOffset, kind: SymbolCdfErrorKind },
        #[error("invalid symbol decoder state at byte {offset}.{bit_offset}: {kind}")] InvalidSymbolDecoderState { offset: ByteOffset, bit_offset: BitOffset, kind: SymbolDecoderErrorKind },
    }
}
impl Error {
    const fn offsets(&self) -> (Option<ByteOffset>, Option<BitOffset>) {
        macro_rules! match_offsets {
            (pair: [$($p:ident),+], byte: [$($b:ident),+], none: [$($n:ident),+]) => {
                match *self {
                    $(Self::$p { offset, bit_offset, .. } => (Some(offset), Some(bit_offset)),)+
                    $(Self::$b { offset, .. } => (Some(offset), None),)+
                    $(Self::$n { .. } => (None, None),)+
                }
            };
        }
        match_offsets!(
            pair: [
                InvalidUvlc, InvalidNs, InvalidRg, InvalidQuantizerMatrix, InvalidQmIndex,
                InvalidTrailingBits, InvalidByteAlignment, InvalidSequenceHeader, InvalidTileParams, InvalidGlobalMotion,
                InvalidObuExtension, InvalidLayerConfigRecord, InvalidAtlasSegment, InvalidPadding,
                InvalidMetadata, InvalidSymbolCdf, InvalidSymbolDecoderState
            ],
            byte: [
                UnexpectedEof, InvalidLeb128, InvalidObuHeader, ObuSizeOutOfRange,
                ObuPayloadOutOfRange
            ],
            none: [Unimplemented, BitWidthTooLarge]
        )
    }
    /// Returns the byte offset associated with this error, if any.
    pub const fn byte_offset(&self) -> Option<ByteOffset> {
        self.offsets().0
    }
    /// Returns the bit offset within [`Self::byte_offset`] associated with this error, if any.
    pub const fn bit_offset(&self) -> Option<BitOffset> {
        self.offsets().1
    }
}
/// Convenience alias for results produced by `splot-core`.
pub type Result<T> = core::result::Result<T, Error>;
#[cfg(test)]
mod tests {
    #[test]
    fn core_error_stays_compact() {
        assert!(core::mem::size_of::<super::Error>() <= 32);
    }
}
