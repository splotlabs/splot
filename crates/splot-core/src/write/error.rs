// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Typed errors for the AV2 bitstream writer (`ENC-BITSTREAM-WRITER`).

use crate::error::SymbolCdfErrorKind;
use thiserror::Error;
error_enums! {
    /// An AV2 bitstream-writer descriptor could not encode the requested value.
    #[derive(Debug, Clone, PartialEq, Eq, Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum WriteError {
        #[error("bit width {requested} exceeds the maximum of {max}")] BitWidthTooLarge { requested: u32, max: u32 },
        #[error("byte width {requested} exceeds the maximum of {max}")] ByteWidthTooLarge { requested: u32, max: u32 },
        #[error("the {descriptor} descriptor requires a width greater than zero")] ZeroWidth { descriptor: &'static str },
        #[error("value {value} does not fit in {width_bits} bit(s)")] ValueTooWide { value: u64, width_bits: u32 },
        #[error("the {descriptor} descriptor cannot encode value {value}")] ValueOutOfRange { descriptor: &'static str, value: i64 },
        #[error("trailing_bits requires at least one bit")] EmptyTrailingBits,
        #[error("OBU header extension flag ({flag}) is inconsistent with header_size_bytes ({size_bytes})")] InconsistentHeader { flag: bool, size_bytes: u8 },
        #[error("no-extension OBU header has non-inferable layer ids (mlayer {embedded}, xlayer {extended})")] NonInferableLayerIds { embedded: u8, extended: u8 },
        #[error("OBU size {total} exceeds the u32 leb128 domain")] ObuTooLarge { total: u64 },
        #[error("writer is not byte-aligned")] WriterNotByteAligned,
        #[error("non-canonical obu_type with raw value {raw}")] NonCanonicalObuType { raw: u8 },
        #[error("non-canonical {what}: model value cannot be reproduced by the §5.4 parser")] NonCanonicalSequenceValue { what: &'static str },
        #[error("sequence header is not fully parsed (stopped at {feature})")] UnwritableSequenceHeader { feature: &'static str },
        #[error("non-canonical {what}: frame-header value cannot be reproduced by the §5.18 parser")] NonCanonicalFrameHeader { what: &'static str },
        #[error("non-canonical {what}: tile-group value cannot be reproduced by the §5.19/§5.20.1 parser")] NonCanonicalTileGroup { what: &'static str },
        #[error("non-canonical {what}: metadata value cannot be reproduced by the §5.17 parser")] NonCanonicalMetadata { what: &'static str },
        #[error("non-canonical {what}: buffer-removal-timing value cannot be reproduced by the §5.12 parser")] NonCanonicalBufferRemovalTiming { what: &'static str },
        #[error("non-canonical {what}: multistream-decoder-operation value cannot be reproduced by the §5.6 parser")] NonCanonicalMsdo { what: &'static str },
        #[error("non-canonical {what}: operating-point-set value cannot be reproduced by the §5.10/§5.11 parser")] NonCanonicalOperatingPointSet { what: &'static str },
        #[error("non-canonical {what}: multi-frame-header value cannot be reproduced by the §5.7 parser")] NonCanonicalMultiFrameHeader { what: &'static str },
        #[error("non-canonical {what}: content-interpretation value cannot be reproduced by the §5.15 parser")] NonCanonicalContentInterpretation { what: &'static str },
        #[error("non-canonical {what}: atlas-segment value cannot be reproduced by the §5.9 parser")] NonCanonicalAtlasSegment { what: &'static str },
        #[error("non-canonical {what}: layer-config-record value cannot be reproduced by the §5.8 parser")] NonCanonicalLayerConfigRecord { what: &'static str },
        #[error("non-canonical {what}: film-grain value cannot be reproduced by the §5.14 parser")] NonCanonicalFilmGrain { what: &'static str },
        #[error("non-canonical {what}: quantizer-matrix value cannot be reproduced by the §5.13 parser")] NonCanonicalQuantizationMatrix { what: &'static str },
        #[error("invalid symbol CDF: {kind}")] InvalidSymbolCdf { kind: SymbolCdfErrorKind },
        #[error("symbol {symbol} is outside the {symbols}-symbol CDF row")] SymbolOutOfRange { symbol: u8, symbols: usize },
        #[error("symbol encoder arithmetic interval collapsed")] SymbolArithmeticRange,
        #[error("symbol encoder payload would require {requested} byte(s), exceeding limit {limit}")] SymbolOutputTooLarge { requested: usize, limit: usize },
        #[error("symbol encoder stream would require {requested} operation(s), exceeding limit {limit}")] SymbolOperationLimit { requested: usize, limit: usize },
        #[error("OBU header type does not select the {payload} payload")] ObuTypePayloadMismatch { payload: &'static str },
    }
}
/// Result alias for [`crate::write::BitWriter`] operations.
pub type WriteResult<T> = core::result::Result<T, WriteError>;
