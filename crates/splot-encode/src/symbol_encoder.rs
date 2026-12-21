// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 8.2 symbol encoder foundation (`ENC-BITSTREAM-WRITER`).
//!
//! This module provides an I/O-free writer for the generic AV2 v1.0.0 § 8.2 symbol-decoder primitive (`docs/spec/av2/1.0.0/08-parsing-process.md#s-8-2`). It deliberately stops before § 8.3 syntax-element CDF selection, tile CDF lifecycle, coefficient syntax, and coded tile traversal.

use splot_core::error::SymbolCdfErrorKind;
use splot_core::headers::frame::size::floor_log2_u32;
use splot_core::symbol::{
    CDF_COUNT_SHIFT, CDF_PROB_SCALE, CdfStorage, CdfUpdateMode, CdfValidationMode, EC_PROB_SHIFT,
    MAX_LITERAL_BITS, RATE_BITS, SYMBOL_RANGE_INIT, Symbol, counted, trusted_rate, update_cdf,
    validate_cdf_shape,
};
use splot_core::tables::conversion::{PARA_ADJUSTMENT_LIST, PROB_INC};
use splot_core::write::{WriteError, WriteResult};

const DEFAULT_MAX_OUTPUT_BYTES: usize = 1 << 20;
const DEFAULT_MAX_OPERATIONS: usize = 1 << 20;
const SYMBOL_VALUE_BITS: u32 = 15;
/// Low 15 bits of the final interval base whose inversion is the § 8.2.4 trailing one bit followed by fourteen zero padding bits.
const EXIT_Y_WINDOW: u64 = (1 << (SYMBOL_VALUE_BITS - 1)) - 1;
const BYPASS_LITERAL_CHUNK_BITS: u32 = 8;
/// `low` settles whole bytes once it holds this many bits and keeps at least 24, so a 16-bit range and its carry always stay inside the register.
const SETTLE_BITS: u32 = 32;

/// `pp(symbol)`, the § 8.2.6 split point of `symbol` in the CDF row `cdf` (layout of [`SymbolEncoder::write_symbol_u16`]) on a 4096 scale: before range rounding, `symbol` takes `pp(symbol - 1) - pp(symbol)` of the scale, with `pp(-1) = 4096`.
#[must_use]
#[inline]
pub fn symbol_split_q12(cdf: &[u16], symbol: usize) -> Option<u32> {
    let n = cdf.len().checked_sub(1)?;
    let row = PROB_INC.get(n.checked_sub(2)?)?;
    if symbol >= n {
        return None;
    }
    let f = if symbol == n - 1 {
        0
    } else {
        CDF_PROB_SCALE.saturating_sub(u32::from(cdf[symbol]))
    };
    Some(((f >> EC_PROB_SHIFT) << 4) + row[symbol] as u32)
}

/// `pp(symbol)` of a row of `n` symbols; `n` must be in `2..=8`.
#[expect(
    clippy::inline_always,
    reason = "hot path of fixed-arity symbol interval"
)]
#[inline(always)]
fn split_q12<T: CdfStorage>(cdf: &[T], n: usize, symbol: usize) -> u32 {
    let f = if symbol == n - 1 {
        0
    } else {
        CDF_PROB_SCALE.saturating_sub(cdf[symbol].to_u32())
    };
    ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[n - 2][symbol] as u32
}

#[expect(
    clippy::inline_always,
    reason = "hot path of fixed-arity symbol interval"
)]
#[inline(always)]
fn split_q12_n<const N: usize>(cdf: &[u16], symbol: usize) -> u32 {
    let f = if symbol == N - 1 {
        0
    } else {
        CDF_PROB_SCALE.saturating_sub(u32::from(cdf[symbol]))
    };
    ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[N - 2][symbol] as u32
}

#[expect(
    clippy::inline_always,
    reason = "measured: inline rate formula when rate_index is zero avoids LUT load"
)]
#[inline(always)]
fn fast_rate_u16<const N: usize>(state: u16) -> (u32, u16) {
    if state.trailing_zeros() >= 7 {
        let count = state >> CDF_COUNT_SHIFT;
        let time_interval = u32::from(count > 15) + u32::from(count > 31);
        let n_term = if N <= 3 { 1 } else { 2 };
        (
            3 + time_interval + n_term,
            state + (u16::from(count < 32) << CDF_COUNT_SHIFT),
        )
    } else {
        let clamped =
            state.min((32u16 << CDF_COUNT_SHIFT) | (state & ((1u16 << CDF_COUNT_SHIFT) - 1)));
        let rate = trusted_rate::<N>(clamped);
        (rate & RATE_BITS, counted(state, rate))
    }
}

#[expect(
    clippy::inline_always,
    reason = "measured: hot CDF update specializes small arity without SIMD mask setup"
)]
#[inline(always)]
fn adapt_cdf_u16_unchecked<const N: usize>(cdf: &mut [u16], index: usize, state: u16) {
    let (r, next_state) = fast_rate_u16::<N>(state);
    if N <= 4 {
        let scale = CDF_PROB_SCALE as i32;
        for (i, entry) in cdf[..N - 1].iter_mut().enumerate() {
            let v = i32::from(*entry);
            *entry = if i < index {
                v.wrapping_sub(v >> r) as u16
            } else {
                v.wrapping_add(scale.wrapping_sub(v) >> r) as u16
            };
        }
    } else {
        u16::adapt_probabilities(cdf, N, r, index);
    }
    cdf[N - 1] = next_state;
}

#[expect(
    clippy::inline_always,
    reason = "measured: hot zero-symbol CDF adaptation avoids shrunk/mask SIMD setup"
)]
#[inline(always)]
fn adapt_cdf_u16_zero<const N: usize>(cdf: &mut [u16], state: u16) {
    let (r, next_state) = fast_rate_u16::<N>(state);
    if N == 4 {
        let w = u64::from(cdf[0]) | (u64::from(cdf[1]) << 16) | (u64::from(cdf[2]) << 32);
        if (w & 0x8000_8000_8000) == 0 {
            let gap = 0x0000_8000_8000_8000u64 - w;
            let mask = (0x7FFF_u64 >> r) * 0x0001_0001_0001u64;
            let updated = w + ((gap >> r) & mask);
            cdf[0] = updated as u16;
            cdf[1] = (updated >> 16) as u16;
            cdf[2] = (updated >> 32) as u16;
            cdf[3] = next_state;
            return;
        }
    }
    let scale = CDF_PROB_SCALE as i32;
    for entry in &mut cdf[..N - 1] {
        let v = i32::from(*entry);
        *entry = v.wrapping_add(scale.wrapping_sub(v) >> r) as u16;
    }
    cdf[N - 1] = next_state;
}

#[inline]
fn adapt_cdf_u16_arity<const N: usize>(cdf: &mut [u16], symbol: Symbol) -> WriteResult<()> {
    let state = cdf[N - 1];
    let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
    if rate_index >= PARA_ADJUSTMENT_LIST.len() {
        return Err(WriteError::InvalidSymbolCdf {
            kind: SymbolCdfErrorKind::AdaptationRateOutOfRange {
                index: (N - 1) as u16,
                value: rate_index as i32,
            },
        });
    }
    let index = usize::from(symbol.get());
    if index >= N {
        return Err(WriteError::SymbolOutOfRange {
            symbol: symbol.get(),
            symbols: N,
        });
    }
    adapt_cdf_u16_unchecked::<N>(cdf, index, state);
    Ok(())
}

/// Adapts `cdf` after `symbol` exactly as [`SymbolEncoder::write_symbol_u16`] does with CDF updates enabled, without coding it; rate models price a symbol with the row, then adapt it.
///
/// # Errors
/// Returns [`WriteError::InvalidSymbolCdf`] for a row of unsupported length or adaptation-rate index and [`WriteError::SymbolOutOfRange`] for a symbol outside it.
#[inline]
pub fn adapt_cdf_u16(cdf: &mut [u16], symbol: Symbol) -> WriteResult<()> {
    match cdf.len() {
        3 => adapt_cdf_u16_arity::<2>(cdf, symbol),
        4 => adapt_cdf_u16_arity::<3>(cdf, symbol),
        5 => adapt_cdf_u16_arity::<4>(cdf, symbol),
        6 => adapt_cdf_u16_arity::<5>(cdf, symbol),
        7 => adapt_cdf_u16_arity::<6>(cdf, symbol),
        8 => adapt_cdf_u16_arity::<7>(cdf, symbol),
        9 => adapt_cdf_u16_arity::<8>(cdf, symbol),
        len => Err(WriteError::InvalidSymbolCdf {
            kind: SymbolCdfErrorKind::UnsupportedLength { len },
        }),
    }
}

/// Configuration for [`SymbolEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolEncoderConfig {
    cdf_update: CdfUpdateMode,
    cdf_validation: CdfValidationMode,
    max_output_bytes: usize,
    max_operations: usize,
}

impl SymbolEncoderConfig {
    /// Creates the default symbol-encoder configuration.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cdf_update: CdfUpdateMode::Enabled,
            cdf_validation: CdfValidationMode::Validated,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_operations: DEFAULT_MAX_OPERATIONS,
        }
    }

    /// Returns the configured CDF update mode.
    #[must_use]
    pub const fn cdf_update_mode(self) -> CdfUpdateMode {
        self.cdf_update
    }

    /// Returns the configured CDF validation mode.
    #[must_use]
    pub const fn cdf_validation_mode(self) -> CdfValidationMode {
        self.cdf_validation
    }

    /// Returns the configured maximum output payload size in bytes.
    #[must_use]
    pub const fn max_output_bytes(self) -> usize {
        self.max_output_bytes
    }

    /// Returns a copy of this configuration with a different CDF update mode.
    #[must_use]
    pub const fn with_cdf_update_mode(mut self, mode: CdfUpdateMode) -> Self {
        self.cdf_update = mode;
        self
    }

    /// Returns a copy of this configuration with a different CDF validation mode.
    #[must_use]
    pub const fn with_cdf_validation_mode(mut self, mode: CdfValidationMode) -> Self {
        self.cdf_validation = mode;
        self
    }

    /// Returns a copy of this configuration with a different output byte limit.
    #[must_use]
    pub const fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    /// Returns a copy of this configuration with a different operation count limit.
    #[must_use]
    pub const fn with_max_operations(mut self, max_operations: usize) -> Self {
        self.max_operations = max_operations;
        self
    }
}

impl Default for SymbolEncoderConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Summary returned after successful AV2 § 8.2 symbol encoding finalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEncoderOutput {
    bytes: Vec<u8>,
    symbol_count: u64,
    operation_count: usize,
}

impl SymbolEncoderOutput {
    /// Returns the finalized tile-payload bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consumes the summary and returns the finalized tile-payload bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Returns the number of counted frame symbols.
    #[must_use]
    pub const fn symbol_count(&self) -> u64 {
        self.symbol_count
    }

    /// Returns the number of primitive operations committed before finalization.
    #[must_use]
    pub const fn operation_count(&self) -> usize {
        self.operation_count
    }
}

/// I/O-free AV2 § 8.2 symbol encoder.
#[derive(Debug, Clone)]
pub struct SymbolEncoder {
    config: SymbolEncoderConfig,
    unbounded: bool,
    range: u32,
    /// Unsettled low bits of the interval base, plus at most one carry bit.
    low: u64,
    /// Width of `low` in bits, without the carry bit.
    low_bits: u32,
    /// Settled high bytes of the interval base, before inversion.
    settled: Vec<u8>,
    /// Bits the decoder consumes after its 15-bit `init_symbol()` read.
    coded_bits: u64,
    symbol_count: u64,
    operation_count: usize,
}

impl SymbolEncoder {
    /// Creates an empty symbol encoder with default configuration.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_config(SymbolEncoderConfig::new())
    }

    /// Creates an empty symbol encoder with `config`.
    #[must_use]
    pub const fn with_config(config: SymbolEncoderConfig) -> Self {
        let unbounded =
            config.max_operations == usize::MAX && config.max_output_bytes == usize::MAX;
        Self {
            config,
            unbounded,
            range: SYMBOL_RANGE_INIT,
            low: 0,
            low_bits: SYMBOL_VALUE_BITS,
            settled: Vec::new(),
            coded_bits: 0,
            symbol_count: 0,
            operation_count: 0,
        }
    }

    /// Pre-reserves space for `bytes` in the settled output buffer.
    pub(crate) fn pre_reserve(&mut self, bytes: usize) {
        let _ = self.settled.try_reserve(bytes);
    }

    /// Returns this encoder's configuration.
    #[must_use]
    pub const fn config(&self) -> SymbolEncoderConfig {
        self.config
    }

    /// Returns the number of counted frame symbols so far.
    #[must_use]
    pub const fn symbol_count(&self) -> u64 {
        self.symbol_count
    }

    /// Returns the number of primitive range steps committed so far.
    #[must_use]
    pub const fn operation_count(&self) -> usize {
        self.operation_count
    }

    /// Writes a pseudo-raw bit with equal probability, inverse to AV2 § 8.2.3.
    ///
    /// # Errors
    /// Returns [`WriteError::SymbolOutputTooLarge`] if accepting the operation would exceed the configured output byte limit, or [`WriteError::SymbolOperationLimit`] if it would exceed the configured primitive operation count.
    pub fn write_bool(&mut self, value: bool) -> WriteResult<()> {
        self.reserve(1, 1)?;
        self.write_bypass(u32::from(value), 1);
        Ok(())
    }

    /// Writes AV2 § 8.2.5 `read_literal(n)` bits, MSB-first.
    ///
    /// # Errors
    /// Returns [`WriteError::BitWidthTooLarge`] when `n > 32`, [`WriteError::ValueTooWide`] when `value` does not fit in `n` bits, [`WriteError::SymbolOutputTooLarge`] if the output limit would be exceeded, or [`WriteError::SymbolOperationLimit`] if the operation limit would be exceeded.
    #[expect(
        clippy::inline_always,
        reason = "hot path of sign and eob bypass literals"
    )]
    #[inline(always)]
    pub fn write_literal(&mut self, value: u32, n: u32) -> WriteResult<()> {
        if n == 1 && value <= 1 {
            self.reserve(1, 1)?;
            self.write_bypass(value, 1);
            self.symbol_count = self.symbol_count.saturating_add(1);
            return Ok(());
        }
        if n > MAX_LITERAL_BITS {
            return Err(WriteError::BitWidthTooLarge {
                requested: n,
                max: MAX_LITERAL_BITS,
            });
        }
        if n < u32::BITS && value >= (1u32 << n) {
            return Err(WriteError::ValueTooWide {
                value: u64::from(value),
                width_bits: n,
            });
        }
        let chunk_count = n.div_ceil(BYPASS_LITERAL_CHUNK_BITS) as usize;
        self.reserve(u64::from(n), chunk_count)?;
        let mut remaining = n;
        while remaining > 0 {
            let chunk_bits = remaining.min(BYPASS_LITERAL_CHUNK_BITS);
            remaining -= chunk_bits;
            let chunk_mask = (1u32 << chunk_bits) - 1;
            let chunk_value = (value >> remaining) & chunk_mask;
            self.write_bypass(chunk_value, chunk_bits);
        }
        self.symbol_count = self.symbol_count.saturating_add(u64::from(n));
        Ok(())
    }

    /// Writes a truncated unary bypass value for [`splot_core::symbol::SymbolDecoder::read_unary`].
    ///
    /// # Errors
    /// Returns [`WriteError::BitWidthTooLarge`] when `max_bits > 32`, [`WriteError::ValueTooWide`] when `value > max_bits`, [`WriteError::SymbolOutputTooLarge`] if the output limit would be exceeded, or [`WriteError::SymbolOperationLimit`] if the operation limit would be exceeded.
    pub fn write_unary(&mut self, value: u32, max_bits: u32) -> WriteResult<()> {
        if max_bits > MAX_LITERAL_BITS {
            return Err(WriteError::BitWidthTooLarge {
                requested: max_bits,
                max: MAX_LITERAL_BITS,
            });
        }
        if value > max_bits {
            return Err(WriteError::ValueTooWide {
                value: u64::from(value),
                width_bits: max_bits,
            });
        }
        let bits = if value < max_bits {
            value.saturating_add(1)
        } else {
            max_bits
        };
        let chunk_count = bits.div_ceil(BYPASS_LITERAL_CHUNK_BITS) as usize;
        self.reserve(u64::from(bits), chunk_count)?;
        let has_terminator = value < max_bits;
        let mut remaining = bits;
        while remaining > 0 {
            let chunk_bits = remaining.min(BYPASS_LITERAL_CHUNK_BITS);
            remaining -= chunk_bits;
            let chunk_value = u32::from(has_terminator && remaining == 0);
            self.write_bypass(chunk_value, chunk_bits);
        }
        self.symbol_count = self.symbol_count.saturating_add(u64::from(bits));
        Ok(())
    }

    /// Writes one AV2 § 8.2.6 symbol from a caller-supplied CDF row.
    ///
    /// # Errors
    /// Returns [`WriteError::InvalidSymbolCdf`] for malformed CDF rows, [`WriteError::SymbolOutOfRange`] for symbols outside the row arity, [`WriteError::SymbolArithmeticRange`] for an impossible arithmetic state, [`WriteError::SymbolOutputTooLarge`] if the output limit would be exceeded, or [`WriteError::SymbolOperationLimit`] if the operation limit would be exceeded.
    pub fn write_symbol(&mut self, cdf: &mut [i32], symbol: Symbol) -> WriteResult<()> {
        self.write_symbol_validated(cdf, symbol)
    }

    #[cold]
    #[inline(never)]
    fn write_trusted_err(kind: SymbolCdfErrorKind) -> WriteError {
        WriteError::InvalidSymbolCdf { kind }
    }

    #[cold]
    #[inline(never)]
    fn write_out_of_range(symbol: u8, symbols: usize) -> WriteError {
        WriteError::SymbolOutOfRange { symbol, symbols }
    }

    #[cold]
    #[inline(never)]
    fn adapt_cdf_u16_wide(cdf: &mut [u16], n: usize, sym: usize, state: u16) {
        match n {
            5 => adapt_cdf_u16_unchecked::<5>(cdf, sym, state),
            6 => adapt_cdf_u16_unchecked::<6>(cdf, sym, state),
            7 => adapt_cdf_u16_unchecked::<7>(cdf, sym, state),
            8 => adapt_cdf_u16_unchecked::<8>(cdf, sym, state),
            _ => {}
        }
    }

    /// Writes one AV2 § 8.2.6 symbol from a compact `u16` CDF row.
    ///
    /// # Errors
    /// In [`CdfValidationMode::Validated`], returns the same errors as [`Self::write_symbol`]. In [`CdfValidationMode::Trusted`], returns the errors documented on [`Self::write_trusted_u16`] (row length, symbol range, adaptation-rate index when updates are enabled, zero interval width, and output/operation limits).
    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient loops need write_symbol_u16 inlined"
    )]
    #[inline(always)]
    pub fn write_symbol_u16(&mut self, cdf: &mut [u16], symbol: Symbol) -> WriteResult<()> {
        if self.config.cdf_validation == CdfValidationMode::Trusted {
            return self.write_trusted_u16(cdf, symbol);
        }
        self.write_symbol_validated(cdf, symbol)
    }

    /// Writes one AV2 § 8.2.6 symbol from a caller-owned `u16` CDF row without full-row probability, monotonicity, or count validation, regardless of [`SymbolEncoderConfig::cdf_validation_mode`].
    ///
    /// # Errors
    /// Returns [`WriteError::InvalidSymbolCdf`] for an unsupported row length or adaptation-rate index (when updates are enabled), [`WriteError::SymbolOutOfRange`] for a symbol outside the row arity, [`WriteError::SymbolArithmeticRange`] for a zero interval width, or limit errors when configured bounds are exceeded.
    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient loops must inline trusted u16 encoding"
    )]
    #[inline(always)]
    pub fn write_trusted_u16(&mut self, cdf: &mut [u16], symbol: Symbol) -> WriteResult<()> {
        let len = cdf.len();
        if !(3..=9).contains(&len) {
            return Err(Self::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength { len },
            ));
        }
        let n = len - 1;
        self.write_trusted_u16_inner(cdf, n, symbol)
    }

    /// Fixed-arity trusted CDF write when `N` (`2..=8`) is statically known.
    #[expect(
        clippy::inline_always,
        reason = "hot path of coefficient symbol coding"
    )]
    #[inline(always)]
    pub fn write_trusted_u16_n<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        symbol: Symbol,
    ) -> WriteResult<()> {
        if !(2..=8).contains(&N) {
            return Err(Self::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength {
                    len: N.saturating_add(1),
                },
            ));
        }
        if cdf.len() != N + 1 {
            return Err(Self::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength { len: cdf.len() },
            ));
        }
        self.write_trusted_u16_arity::<N>(cdf, symbol)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: zero-symbol coding hot path in coefficient loop"
    )]
    #[inline(always)]
    fn write_trusted_u16_zero_n<const N: usize>(&mut self, cdf: &mut [u16]) -> WriteResult<()> {
        let update = self.config.cdf_update == CdfUpdateMode::Enabled;
        let state = if update {
            let state = cdf[N - 1];
            let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
            if rate_index >= PARA_ADJUSTMENT_LIST.len() {
                return Err(Self::write_trusted_err(
                    SymbolCdfErrorKind::AdaptationRateOutOfRange {
                        index: (N - 1) as u16,
                        value: rate_index as i32,
                    },
                ));
            }
            state
        } else {
            0
        };
        let r8 = self.range >> 8;
        let f = CDF_PROB_SCALE.saturating_sub(u32::from(cdf[0]));
        let s = ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[N - 2][0] as u32;
        let cur = ((r8 * s) >> 7) << 3;
        if self.range <= cur {
            return Err(WriteError::SymbolArithmeticRange);
        }
        let width = self.range - cur;
        if width >= (1 << SYMBOL_VALUE_BITS) {
            if self.unbounded {
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(0, 1)?;
            }
            self.low += u64::from(cur);
            self.range = width;
        } else {
            let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
            if self.unbounded {
                if self.settled.capacity().saturating_sub(self.settled.len()) < 4 {
                    self.grow_settled()?;
                }
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(u64::from(bits), 1)?;
            }
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.low_bits += bits;
            self.coded_bits += u64::from(bits);
            if self.low_bits >= SETTLE_BITS {
                self.settle_pending_bytes();
            }
        }
        self.symbol_count = self.symbol_count.saturating_add(1);
        if update {
            adapt_cdf_u16_zero::<N>(cdf, state);
        }
        Ok(())
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient loop must inline trusted u16 encoding"
    )]
    #[inline(always)]
    fn write_trusted_u16_coeff_n<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        symbol: Symbol,
    ) -> WriteResult<()> {
        if !(2..=8).contains(&N) || cdf.len() != N + 1 {
            return self.write_trusted_u16_n::<N>(cdf, symbol);
        }
        let sym = usize::from(symbol.get());
        if sym >= N {
            return Err(Self::write_out_of_range(symbol.get(), N));
        }
        let update = self.config.cdf_update == CdfUpdateMode::Enabled;
        let state = if update {
            let state = cdf[N - 1];
            let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
            if rate_index >= PARA_ADJUSTMENT_LIST.len() {
                return Err(Self::write_trusted_err(
                    SymbolCdfErrorKind::AdaptationRateOutOfRange {
                        index: (N - 1) as u16,
                        value: rate_index as i32,
                    },
                ));
            }
            state
        } else {
            0
        };
        let (cur, width) = self.symbol_interval_n::<N>(cdf, sym)?;
        if width >= (1 << SYMBOL_VALUE_BITS) {
            if self.unbounded {
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(0, 1)?;
            }
            self.low += u64::from(cur);
            self.range = width;
        } else {
            let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
            if self.unbounded {
                if self.settled.capacity().saturating_sub(self.settled.len()) < 4 {
                    self.grow_settled()?;
                }
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(u64::from(bits), 1)?;
            }
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.low_bits += bits;
            self.coded_bits += u64::from(bits);
            if self.low_bits >= SETTLE_BITS {
                self.settle_pending_bytes();
            }
        }
        self.symbol_count = self.symbol_count.saturating_add(1);
        if update {
            adapt_cdf_u16_unchecked::<N>(cdf, sym, state);
        }
        Ok(())
    }

    #[inline]
    fn write_trusted_u16_arity<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        symbol: Symbol,
    ) -> WriteResult<()> {
        let sym = usize::from(symbol.get());
        if sym >= N {
            return Err(Self::write_out_of_range(symbol.get(), N));
        }
        let update = self.config.cdf_update == CdfUpdateMode::Enabled;
        let state = if update {
            let state = cdf[N - 1];
            let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
            if rate_index >= PARA_ADJUSTMENT_LIST.len() {
                return Err(Self::write_trusted_err(
                    SymbolCdfErrorKind::AdaptationRateOutOfRange {
                        index: (N - 1) as u16,
                        value: rate_index as i32,
                    },
                ));
            }
            state
        } else {
            0
        };
        self.commit_symbol_interval_n::<N>(cdf, sym)?;
        if update {
            adapt_cdf_u16_unchecked::<N>(cdf, sym, state);
        }
        Ok(())
    }

    #[inline]
    fn write_trusted_u16_inner(
        &mut self,
        cdf: &mut [u16],
        n: usize,
        symbol: Symbol,
    ) -> WriteResult<()> {
        let sym = usize::from(symbol.get());
        if sym >= n {
            return Err(Self::write_out_of_range(symbol.get(), n));
        }
        let update = self.config.cdf_update == CdfUpdateMode::Enabled;
        let state = if update {
            let state = cdf[n - 1];
            let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
            if rate_index >= PARA_ADJUSTMENT_LIST.len() {
                return Err(Self::write_trusted_err(
                    SymbolCdfErrorKind::AdaptationRateOutOfRange {
                        index: (n - 1) as u16,
                        value: rate_index as i32,
                    },
                ));
            }
            state
        } else {
            0
        };
        self.commit_symbol_interval(cdf, n, sym)?;
        if update {
            match n {
                2 => adapt_cdf_u16_unchecked::<2>(cdf, sym, state),
                3 => adapt_cdf_u16_unchecked::<3>(cdf, sym, state),
                4 => adapt_cdf_u16_unchecked::<4>(cdf, sym, state),
                _ => Self::adapt_cdf_u16_wide(cdf, n, sym, state),
            }
        }
        Ok(())
    }

    fn write_symbol_validated<T: CdfStorage>(
        &mut self,
        cdf: &mut [T],
        symbol: Symbol,
    ) -> WriteResult<()> {
        let shape =
            validate_cdf_shape(cdf).map_err(|kind| WriteError::InvalidSymbolCdf { kind })?;
        let sym = usize::from(symbol.get());
        if sym >= shape.n {
            return Err(WriteError::SymbolOutOfRange {
                symbol: symbol.get(),
                symbols: shape.n,
            });
        }
        self.commit_symbol_interval(cdf, shape.n, sym)?;
        if self.config.cdf_update == CdfUpdateMode::Enabled {
            update_cdf(cdf, shape, sym);
        }
        Ok(())
    }

    #[inline]
    fn commit_symbol_interval_n<const N: usize>(
        &mut self,
        cdf: &[u16],
        symbol: usize,
    ) -> WriteResult<()> {
        let (cur, width) = self.symbol_interval_n::<N>(cdf, symbol)?;
        if width >= (1 << SYMBOL_VALUE_BITS) {
            if self.unbounded {
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(0, 1)?;
            }
            self.low += u64::from(cur);
            self.range = width;
        } else {
            let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
            if self.unbounded {
                if self.settled.capacity().saturating_sub(self.settled.len()) < 4 {
                    self.grow_settled()?;
                }
                self.operation_count = self.operation_count.wrapping_add(1);
            } else {
                self.reserve_bounded(u64::from(bits), 1)?;
            }
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.low_bits += bits;
            self.coded_bits += u64::from(bits);
            if self.low_bits >= SETTLE_BITS {
                self.settle_pending_bytes();
            }
        }
        self.symbol_count = self.symbol_count.saturating_add(1);
        Ok(())
    }

    #[inline]
    fn commit_symbol_interval<T: CdfStorage>(
        &mut self,
        cdf: &[T],
        n: usize,
        symbol: usize,
    ) -> WriteResult<()> {
        let (cur, width) = self.symbol_interval(cdf, n, symbol)?;
        let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
        self.reserve(u64::from(bits), 1)?;
        self.low = (self.low + u64::from(cur)) << bits;
        self.range = width << bits;
        self.advance(bits);
        self.symbol_count = self.symbol_count.saturating_add(1);
        Ok(())
    }

    /// Finalizes the symbol payload and returns owned tile-payload bytes.
    ///
    /// The payload is the shortest one § 8.2.4 `exit_symbol()` accepts: the coded bits, the trailing one bit, and zero bits up to the byte boundary. The final base is the smallest one in `[low, low + range)` that ends in the exit window; `range >= 2^15` makes it exist. One bits pad the base to whole bytes, and they invert to zero padding.
    ///
    /// # Errors
    /// Returns [`WriteError::SymbolOutputTooLarge`] if the finalized payload cannot fit in the configured output limit.
    pub fn finish(mut self) -> WriteResult<SymbolEncoderOutput> {
        let len = self.payload_len(self.coded_bits)?;
        if len > self.config.max_output_bytes {
            return Err(WriteError::SymbolOutputTooLarge {
                requested: len,
                limit: self.config.max_output_bytes,
            });
        }
        self.low += EXIT_Y_WINDOW.wrapping_sub(self.low) & ((1 << SYMBOL_VALUE_BITS) - 1);
        let pad = (8 - self.low_bits % 8) % 8;
        self.low = (self.low << pad) | ((1 << pad) - 1);
        self.low_bits += pad;
        self.settled
            .try_reserve_exact(self.low_bits as usize / 8)
            .map_err(|_| WriteError::SymbolOutputTooLarge {
                requested: len,
                limit: self.config.max_output_bytes,
            })?;
        while self.low_bits > 0 {
            self.settle_byte();
        }
        let mut bytes = self.settled;
        bytes.truncate(len);
        for byte in &mut bytes {
            *byte = !*byte;
        }
        Ok(SymbolEncoderOutput {
            bytes,
            symbol_count: self.symbol_count,
            operation_count: self.operation_count,
        })
    }

    /// Writes `bits <= 8` bypass bits, MSB-first.
    fn write_bypass(&mut self, value: u32, bits: u32) {
        debug_assert!(bits <= BYPASS_LITERAL_CHUNK_BITS);
        let zeros = !value & ((1 << bits) - 1);
        self.low = (self.low << bits) + u64::from(self.range) * u64::from(zeros);
        self.advance(bits);
    }

    #[inline]
    fn advance(&mut self, bits: u32) {
        self.low_bits += bits;
        self.coded_bits += u64::from(bits);
        if self.low_bits >= SETTLE_BITS {
            self.settle_pending_bytes();
        }
    }

    #[cold]
    #[inline(never)]
    fn settle_pending_bytes(&mut self) {
        self.settle_byte();
        if self.low_bits >= SETTLE_BITS {
            self.settle_byte();
        }
    }

    /// Moves the top byte of `low` into `settled`, carrying into the bytes already settled. The interval never leaves `[0, 2^(15 + K))`, so the carry always stops inside `settled`.
    #[inline]
    fn settle_byte(&mut self) {
        let shift = self.low_bits - 8;
        let byte = self.low >> shift;
        if byte > 0xff {
            self.propagate_carry();
        }
        self.settled.push(byte as u8);
        self.low &= (1 << shift) - 1;
        self.low_bits = shift;
    }

    #[cold]
    #[inline(never)]
    fn propagate_carry(&mut self) {
        for settled in self.settled.iter_mut().rev() {
            let (sum, overflow) = settled.overflowing_add(1);
            *settled = sum;
            if !overflow {
                break;
            }
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "hot path of fixed-arity symbol interval coding"
    )]
    #[inline(always)]
    fn symbol_interval_n<const N: usize>(
        &self,
        cdf: &[u16],
        target: usize,
    ) -> WriteResult<(u32, u32)> {
        let r8 = self.range >> 8;
        let (prev, cur) = if target == 0 {
            let f = CDF_PROB_SCALE.saturating_sub(u32::from(cdf[0]));
            let s = ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[N - 2][0] as u32;
            (self.range, ((r8 * s) >> 7) << 3)
        } else if target == N - 1 {
            (((r8 * split_q12_n::<N>(cdf, target - 1)) >> 7) << 3, 0)
        } else {
            (
                ((r8 * split_q12_n::<N>(cdf, target - 1)) >> 7) << 3,
                ((r8 * split_q12_n::<N>(cdf, target)) >> 7) << 3,
            )
        };
        if prev <= cur {
            return Err(WriteError::SymbolArithmeticRange);
        }
        Ok((cur, prev - cur))
    }

    /// Returns the base offset `cur` and width of `target`'s interval, as the decoder search in § 8.2.6 derives them from the current range.
    #[expect(clippy::inline_always, reason = "hot path of symbol interval coding")]
    #[inline(always)]
    fn symbol_interval<T: CdfStorage>(
        &self,
        cdf: &[T],
        n: usize,
        target: usize,
    ) -> WriteResult<(u32, u32)> {
        let r8 = self.range >> 8;
        let (prev, cur) = if target == 0 {
            let f = CDF_PROB_SCALE.saturating_sub(cdf[0].to_u32());
            let s = ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[n - 2][0] as u32;
            (self.range, ((r8 * s) >> 7) << 3)
        } else if target == n - 1 {
            (((r8 * split_q12(cdf, n, target - 1)) >> 7) << 3, 0)
        } else {
            (
                ((r8 * split_q12(cdf, n, target - 1)) >> 7) << 3,
                ((r8 * split_q12(cdf, n, target)) >> 7) << 3,
            )
        };
        if prev <= cur {
            return Err(WriteError::SymbolArithmeticRange);
        }
        Ok((cur, prev - cur))
    }

    #[cold]
    #[inline(never)]
    fn grow_settled(&mut self) -> WriteResult<()> {
        self.settled
            .try_reserve(1024)
            .map_err(|_| WriteError::SymbolOutputTooLarge {
                requested: self.settled.len().saturating_add(1024),
                limit: self.config.max_output_bytes,
            })
    }

    /// Checks the limits for one more write and reserves its settled bytes, so the write itself cannot fail.
    #[inline]
    fn reserve(&mut self, additional_bits: u64, additional_operations: usize) -> WriteResult<()> {
        if self.unbounded {
            if self.settled.capacity().saturating_sub(self.settled.len()) < 4 {
                self.grow_settled()?;
            }
            self.operation_count = self.operation_count.wrapping_add(additional_operations);
            return Ok(());
        }
        self.reserve_bounded(additional_bits, additional_operations)
    }

    #[cold]
    #[inline(never)]
    fn reserve_bounded(
        &mut self,
        additional_bits: u64,
        additional_operations: usize,
    ) -> WriteResult<()> {
        let limit = self.config.max_operations;
        let operations = self
            .operation_count
            .checked_add(additional_operations)
            .ok_or(WriteError::SymbolOperationLimit {
                requested: usize::MAX,
                limit,
            })?;
        if operations > limit {
            return Err(WriteError::SymbolOperationLimit {
                requested: operations,
                limit,
            });
        }
        let limit = self.config.max_output_bytes;
        let coded_bits = self.coded_bits.checked_add(additional_bits).ok_or(
            WriteError::SymbolOutputTooLarge {
                requested: usize::MAX,
                limit,
            },
        )?;
        let requested = self.payload_len(coded_bits)?;
        if requested > limit {
            return Err(WriteError::SymbolOutputTooLarge { requested, limit });
        }
        if requested > self.settled.capacity() {
            self.settled
                .try_reserve(requested - self.settled.len())
                .map_err(|_| WriteError::SymbolOutputTooLarge { requested, limit })?;
        }
        self.operation_count = operations;
        Ok(())
    }

    /// Returns the payload length for `coded_bits` plus the trailing one bit.
    fn payload_len(&self, coded_bits: u64) -> WriteResult<usize> {
        coded_bits
            .checked_add(8)
            .and_then(|bits| usize::try_from(bits / 8).ok())
            .ok_or(WriteError::SymbolOutputTooLarge {
                requested: usize::MAX,
                limit: self.config.max_output_bytes,
            })
    }
}

/// Receives § 8.2 symbol syntax. [`SymbolEncoder`] codes it; a rate model can price it instead, so a search and the final stream share one syntax walk.
pub trait SymbolSink {
    /// An `S()` symbol coded with `cdf`, which adapts when coding adapts.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the symbol.
    fn symbol(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()>;
    /// Fixed-arity `S()` symbol coded with `cdf` of length `N + 1`.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the symbol.
    #[inline]
    fn symbol_n<const N: usize>(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()> {
        self.symbol(cdf, value)
    }
    /// Fixed-arity `S()` coefficient symbol coded with `cdf` of length `N + 1`.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the symbol.
    #[inline]
    fn symbol_coeff_n<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        value: Symbol,
    ) -> WriteResult<()> {
        self.symbol_n::<N>(cdf, value)
    }
    /// Optional fast-path coefficient coding session for trusted unbounded updating encoders.
    #[inline]
    fn try_fast_coeff_session(&mut self) -> Option<FastCoeffSession<'_>> {
        None
    }
    /// Fixed-arity `S()` zero symbol (`value == 0`) coded with `cdf` of length `N + 1`.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the symbol.
    #[inline]
    fn symbol_zero_n<const N: usize>(&mut self, cdf: &mut [u16]) -> WriteResult<()> {
        self.symbol_n::<N>(cdf, Symbol::new(0))
    }
    /// An `L(1)` single-bit literal.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the literal.
    #[inline]
    fn literal_bit(&mut self, bit: u32) -> WriteResult<()> {
        self.literal(bit & 1, 1)
    }
    /// An `L(n)` literal of `bits` bits.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the literal.
    fn literal(&mut self, value: u32, bits: u32) -> WriteResult<()>;
    /// A unary prefix of at most `max_bits` bits.
    ///
    /// # Errors
    /// Returns [`WriteError`] when the sink cannot take the prefix.
    fn unary(&mut self, value: u32, max_bits: u32) -> WriteResult<()>;
}

impl SymbolSink for SymbolEncoder {
    #[expect(
        clippy::inline_always,
        reason = "measured: inline symbol encoding into coefficient walk"
    )]
    #[inline(always)]
    fn symbol(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()> {
        self.write_symbol_u16(cdf, value)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: fixed-arity coefficient symbol coding"
    )]
    #[inline(always)]
    fn symbol_n<const N: usize>(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()> {
        if self.config.cdf_validation == CdfValidationMode::Trusted {
            self.write_trusted_u16_n::<N>(cdf, value)
        } else {
            self.write_symbol_u16(cdf, value)
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: fixed-arity coefficient symbol coding in walk"
    )]
    #[inline(always)]
    fn symbol_coeff_n<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        value: Symbol,
    ) -> WriteResult<()> {
        if self.config.cdf_validation == CdfValidationMode::Trusted {
            self.write_trusted_u16_coeff_n::<N>(cdf, value)
        } else {
            self.write_symbol_u16(cdf, value)
        }
    }

    #[inline]
    fn try_fast_coeff_session(&mut self) -> Option<FastCoeffSession<'_>> {
        (self.unbounded
            && self.config.cdf_validation == CdfValidationMode::Trusted
            && self.config.cdf_update == CdfUpdateMode::Enabled)
            .then(|| FastCoeffSession {
                range: self.range,
                low: self.low,
                low_bits: self.low_bits,
                coded_bits: self.coded_bits,
                syms: 0,
                encoder: self,
            })
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: fixed-arity zero coefficient symbol coding"
    )]
    #[inline(always)]
    fn symbol_zero_n<const N: usize>(&mut self, cdf: &mut [u16]) -> WriteResult<()> {
        if self.config.cdf_validation == CdfValidationMode::Trusted
            && (2..=8).contains(&N)
            && cdf.len() == N + 1
        {
            self.write_trusted_u16_zero_n::<N>(cdf)
        } else {
            self.symbol_n::<N>(cdf, Symbol::new(0))
        }
    }

    #[expect(clippy::inline_always, reason = "hot path of single-bit bypass")]
    #[inline(always)]
    fn literal_bit(&mut self, bit: u32) -> WriteResult<()> {
        self.reserve(1, 1)?;
        self.write_bypass(bit & 1, 1);
        self.symbol_count = self.symbol_count.saturating_add(1);
        Ok(())
    }

    #[expect(clippy::inline_always, reason = "hot path of literal bypass")]
    #[inline(always)]
    fn literal(&mut self, value: u32, bits: u32) -> WriteResult<()> {
        self.write_literal(value, bits)
    }

    #[inline]
    fn unary(&mut self, value: u32, max_bits: u32) -> WriteResult<()> {
        self.write_unary(value, max_bits)
    }
}

impl Default for SymbolEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Register-cached symbol encoder handle for trusted, updating, unbounded coefficient walks.
pub struct FastCoeffSession<'a> {
    range: u32,
    low: u64,
    low_bits: u32,
    coded_bits: u64,
    syms: u64,
    encoder: &'a mut SymbolEncoder,
}

impl FastCoeffSession<'_> {
    #[cold]
    #[inline(never)]
    fn settle_pending(&mut self) {
        while self.low_bits >= SETTLE_BITS {
            let shift = self.low_bits - 8;
            let byte = self.low >> shift;
            if byte > 0xff {
                self.encoder.propagate_carry();
            }
            self.encoder.settled.push(byte as u8);
            self.low &= (1 << shift) - 1;
            self.low_bits = shift;
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "hot path of fixed-arity zero coefficient walk"
    )]
    #[inline(always)]
    pub fn emit_zero_n<const N: usize>(&mut self, cdf: &mut [u16]) -> WriteResult<()> {
        if !(2..=8).contains(&N) || cdf.len() != N + 1 {
            return Err(SymbolEncoder::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength { len: cdf.len() },
            ));
        }
        let Ok(arr): std::result::Result<&mut [u16; N], _> = (&mut cdf[..N]).try_into() else {
            unreachable!();
        };
        let state = arr[N - 1];
        let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
        if rate_index >= PARA_ADJUSTMENT_LIST.len() {
            return Err(SymbolEncoder::write_trusted_err(
                SymbolCdfErrorKind::AdaptationRateOutOfRange {
                    index: (N - 1) as u16,
                    value: rate_index as i32,
                },
            ));
        }
        let r8 = self.range >> 8;
        let f = CDF_PROB_SCALE.saturating_sub(u32::from(arr[0]));
        let s = ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[N - 2][0] as u32;
        let cur = ((r8 * s) >> 7) << 3;
        if self.range <= cur {
            return Err(WriteError::SymbolArithmeticRange);
        }
        let width = self.range - cur;
        if width >= (1 << SYMBOL_VALUE_BITS) {
            self.low += u64::from(cur);
            self.range = width;
        } else {
            let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
            let next_low_bits = self.low_bits + bits;
            if next_low_bits >= SETTLE_BITS
                && self
                    .encoder
                    .settled
                    .capacity()
                    .saturating_sub(self.encoder.settled.len())
                    < 4
            {
                self.encoder.grow_settled()?;
            }
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.low_bits = next_low_bits;
            self.coded_bits += u64::from(bits);
            if next_low_bits >= SETTLE_BITS {
                self.settle_pending();
            }
        }
        self.syms += 1;
        adapt_cdf_u16_zero::<N>(arr, state);
        Ok(())
    }

    #[inline]
    pub fn emit_n<const N: usize>(&mut self, cdf: &mut [u16], value: u8) -> WriteResult<()> {
        if !(2..=8).contains(&N) || cdf.len() != N + 1 {
            return Err(SymbolEncoder::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength { len: cdf.len() },
            ));
        }
        let Ok(arr): std::result::Result<&mut [u16; N], _> = (&mut cdf[..N]).try_into() else {
            unreachable!();
        };
        let sym = usize::from(value);
        if sym >= N {
            return Err(SymbolEncoder::write_out_of_range(value, N));
        }
        let state = arr[N - 1];
        let rate_index = usize::from(state & ((1u16 << CDF_COUNT_SHIFT) - 1));
        if rate_index >= PARA_ADJUSTMENT_LIST.len() {
            return Err(SymbolEncoder::write_trusted_err(
                SymbolCdfErrorKind::AdaptationRateOutOfRange {
                    index: (N - 1) as u16,
                    value: rate_index as i32,
                },
            ));
        }
        let r8 = self.range >> 8;
        let (prev, cur) = if sym == 0 {
            (self.range, ((r8 * split_q12_n::<N>(arr, 0)) >> 7) << 3)
        } else if sym == N - 1 {
            (((r8 * split_q12_n::<N>(arr, sym - 1)) >> 7) << 3, 0)
        } else {
            (
                ((r8 * split_q12_n::<N>(arr, sym - 1)) >> 7) << 3,
                ((r8 * split_q12_n::<N>(arr, sym)) >> 7) << 3,
            )
        };
        if prev <= cur {
            return Err(WriteError::SymbolArithmeticRange);
        }
        let width = prev - cur;
        if width >= (1 << SYMBOL_VALUE_BITS) {
            self.low += u64::from(cur);
            self.range = width;
        } else {
            let bits = SYMBOL_VALUE_BITS - floor_log2_u32(width);
            let next_low_bits = self.low_bits + bits;
            if next_low_bits >= SETTLE_BITS
                && self
                    .encoder
                    .settled
                    .capacity()
                    .saturating_sub(self.encoder.settled.len())
                    < 4
            {
                self.encoder.grow_settled()?;
            }
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.low_bits = next_low_bits;
            self.coded_bits += u64::from(bits);
            if next_low_bits >= SETTLE_BITS {
                self.settle_pending();
            }
        }
        self.syms += 1;
        adapt_cdf_u16_unchecked::<N>(arr, sym, state);
        Ok(())
    }

    #[inline]
    pub fn emit_dyn(&mut self, cdf: &mut [u16], value: u8) -> WriteResult<()> {
        match cdf.len() {
            3 => self.emit_n::<2>(cdf, value),
            4 => self.emit_n::<3>(cdf, value),
            5 => self.emit_n::<4>(cdf, value),
            6 => self.emit_n::<5>(cdf, value),
            7 => self.emit_n::<6>(cdf, value),
            8 => self.emit_n::<7>(cdf, value),
            9 => self.emit_n::<8>(cdf, value),
            len => Err(SymbolEncoder::write_trusted_err(
                SymbolCdfErrorKind::UnsupportedLength { len },
            )),
        }
    }
}

impl Drop for FastCoeffSession<'_> {
    #[inline]
    fn drop(&mut self) {
        self.encoder.range = self.range;
        self.encoder.low = self.low;
        self.encoder.low_bits = self.low_bits;
        self.encoder.coded_bits = self.coded_bits;
        self.encoder.symbol_count = self.encoder.symbol_count.saturating_add(self.syms);
        self.encoder.operation_count = self
            .encoder
            .operation_count
            .wrapping_add(self.syms as usize);
    }
}

#[cfg(test)]
#[path = "symbol_encoder_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "symbol_encoder_proptests.rs"]
mod proptests;
