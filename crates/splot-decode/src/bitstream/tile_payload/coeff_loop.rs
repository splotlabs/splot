// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coefficient-loop foundation helpers.

use splot_core::Error as CoreError;
pub(crate) use splot_core::coefficient::{COEFF_BASE_RANGE, LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
use splot_core::symbol::SymbolDecoder;
use splot_core::tables::conversion::{
    ADJUSTED_TX_SIZE, TX_HEIGHT, TX_HEIGHT_LOG2, TX_SIZE_SQR, TX_SIZE_SQR_UP, TX_WIDTH,
    TX_WIDTH_LOG2,
};
use splot_recon::TransformClass;

use super::cdf::block_read::{BlockSymbolTraceReadError, read_row, row_at};
use super::cdf::{EobPtSize, TileCdfSubset};
use super::coeff_state::TileCoeffStateError;
use quant_state::CoeffQuantStateWriteError;
use read_quant::CoeffReadQuantError;

const EOB_MULTISIZE_OFFSET: usize = 4;
const MAX_NONZERO_EOB_PT: usize = 11;
const TX_SIZES: usize = 25;

/// The coefficient geometry of one `TxSize`: its 4x4 extent, the
/// `Adjusted_Tx_Size` coefficient extent (§ 7.13.3), the `all_zero` and
/// level transform-size context `(Tx_Size_Sqr + Tx_Size_Sqr_Up + 1) >> 1`
/// and the EOB symbol size (§ 5.20.7.27).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TxGeometry {
    pub(crate) scan_offset: u16,
    pub(crate) w4: u8,
    pub(crate) h4: u8,
    pub(crate) width: u8,
    pub(crate) height: u8,
    pub(crate) width_log2: u8,
    pub(crate) height_log2: u8,
    pub(crate) size_ctx: u8,
    pub(crate) eob_size: EobPtSize,
}

/// [`TxGeometry`] by `TxSize`.
pub(crate) static TX_GEOMETRY: [TxGeometry; TX_SIZES] = {
    let mut out = [TxGeometry {
        scan_offset: 0,
        w4: 0,
        h4: 0,
        width: 0,
        height: 0,
        width_log2: 0,
        height_log2: 0,
        size_ctx: 0,
        eob_size: EobPtSize::Pt16,
    }; TX_SIZES];
    let mut tx_size = 0;
    while tx_size < TX_SIZES {
        let adjusted = ADJUSTED_TX_SIZE[tx_size] as usize;
        let (width_log2, height_log2) = (TX_WIDTH_LOG2[adjusted], TX_HEIGHT_LOG2[adjusted]);
        out[tx_size] = TxGeometry {
            scan_offset: transform_block::scan_shape_offset(
                width_log2 as usize - 2,
                height_log2 as usize - 2,
            ) as u16,
            w4: (TX_WIDTH[tx_size] >> 2) as u8,
            h4: (TX_HEIGHT[tx_size] >> 2) as u8,
            width: TX_WIDTH[adjusted] as u8,
            height: TX_HEIGHT[adjusted] as u8,
            width_log2: width_log2 as u8,
            height_log2: height_log2 as u8,
            size_ctx: ((TX_SIZE_SQR[tx_size] + TX_SIZE_SQR_UP[tx_size] + 1) >> 1) as u8,
            eob_size: eob_pt_size(
                width_log2 as usize + height_log2 as usize - EOB_MULTISIZE_OFFSET,
            ),
        };
        tx_size += 1;
    }
    out
};
pub(crate) mod base_level_pass;
pub(crate) mod fsc_block;
pub(crate) mod ordinary_pass;
pub(crate) mod quant_state;
pub(crate) mod read_quant;
pub(crate) mod sign_symbol;
pub(crate) mod transform_block;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CoeffBaseSymbolReadError {
    #[error("coefficient base symbol read failed: {0}")]
    SymbolRead(#[from] BlockSymbolTraceReadError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CoeffQuantPassError {
    #[error("coefficient quant pass read_quant failed: {0}")]
    ReadQuant(#[from] CoeffReadQuantError),
    #[error("coefficient quant pass write failed: {0}")]
    QuantState(#[from] CoeffQuantStateWriteError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffScanEntry {
    scan_index: usize,
    pos: usize,
    row: usize,
    col: usize,
}

impl CoeffScanEntry {
    pub(crate) const fn new(scan_index: usize, pos: usize, row: usize, col: usize) -> Self {
        Self {
            scan_index,
            pos,
            row,
            col,
        }
    }

    #[must_use]
    pub(crate) const fn scan_index(self) -> usize {
        self.scan_index
    }

    #[must_use]
    pub(crate) const fn pos(self) -> usize {
        self.pos
    }

    #[must_use]
    pub(crate) const fn row(self) -> usize {
        self.row
    }

    #[must_use]
    pub(crate) const fn col(self) -> usize {
        self.col
    }
}

/// The EOB of a nonzero block with its transform geometry; the block state
/// is created by the pass that fills it, so this stays small.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NonZeroCoeffBlockStart {
    eob_read: usize,
    tx: &'static TxGeometry,
}

impl NonZeroCoeffBlockStart {
    #[must_use]
    pub(crate) const fn eob_read(&self) -> usize {
        self.eob_read
    }

    #[must_use]
    pub(crate) const fn tx(&self) -> &'static TxGeometry {
        self.tx
    }

    #[must_use]
    pub(crate) const fn coeff_count(&self) -> usize {
        self.tx.width as usize * self.tx.height as usize
    }
}

/// Reads the EOB of a nonzero block of plane `plane` with geometry `tx`.
pub(crate) fn read_nonzero_coeff_block_start(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    tx: &'static TxGeometry,
    plane: usize,
    is_inter: bool,
) -> Result<NonZeroCoeffBlockStart, CoeffLoopContextError> {
    let input = NonZeroCoeffEobSymbolInput {
        size: tx.eob_size,
        eob_ctx: eob_context(plane, is_inter),
    };
    let eob_read = read_nonzero_coeff_eob(cdfs, symbols, input)?;
    Ok(NonZeroCoeffBlockStart { eob_read, tx })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffMaxLevelConfig {
    pub(crate) plane: usize,
    pub(crate) tx_class: TransformClass,
    pub(crate) is_hidden: bool,
}

#[inline]
pub(crate) fn derive_coeff_max_level(entry: CoeffScanEntry, config: CoeffMaxLevelConfig) -> u32 {
    let is_low_frequency = coeff_is_low_frequency(entry, config.plane, config.tx_class);
    if config.is_hidden && entry.scan_index() == 0 {
        NUM_BASE_LEVELS + 1
    } else {
        visible_max_level(is_low_frequency, config.plane)
    }
}

/// `maxLevel` of a coefficient whose level parity is not hidden.
#[inline]
pub(crate) const fn visible_max_level(is_low_frequency: bool, plane: usize) -> u32 {
    match (is_low_frequency, plane == 0) {
        (true, true) => LF_NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1,
        (true, false) => LF_NUM_BASE_LEVELS + 1,
        (false, _) => NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1,
    }
}

#[inline]
pub(crate) fn coeff_is_low_frequency(
    entry: CoeffScanEntry,
    plane: usize,
    tx_class: TransformClass,
) -> bool {
    let is_luma = plane == 0;
    let coordinate = match tx_class {
        TransformClass::TwoD => entry.row().saturating_add(entry.col()),
        TransformClass::Horizontal => entry.col(),
        TransformClass::Vertical => entry.row(),
    };
    let limit = match (tx_class, is_luma) {
        (TransformClass::TwoD, true) => 4,
        (TransformClass::Horizontal | TransformClass::Vertical, true) => 2,
        (_, false) => 1,
    };
    coordinate < limit
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CoeffParseErrorClass {
    Allocation,
    Malformed { spec_section: &'static str },
    EntropyState,
    CoefficientState,
}

pub(crate) fn classify_coeff_parse_error(
    error: &(dyn std::error::Error + 'static),
    syntax_spec_section: &'static str,
) -> CoeffParseErrorClass {
    let mut source = Some(error);
    let mut source_spec_section = syntax_spec_section;
    while let Some(current) = source {
        if current
            .downcast_ref::<std::collections::TryReserveError>()
            .is_some()
        {
            return CoeffParseErrorClass::Allocation;
        }
        if matches!(
            current.downcast_ref::<CoeffLoopContextError>(),
            Some(CoeffLoopContextError::InvalidPt512EobExtra { .. })
        ) {
            return CoeffParseErrorClass::Malformed {
                spec_section: "6.19.7.23",
            };
        }
        if matches!(
            current.downcast_ref::<quant_state::CoeffQuantStateWriteError>(),
            Some(quant_state::CoeffQuantStateWriteError::QuantMagnitudeOutOfRange { .. })
        ) {
            return CoeffParseErrorClass::Malformed {
                spec_section: "6.19.7.23",
            };
        }
        if let Some(read_quant_error) = current.downcast_ref::<read_quant::CoeffReadQuantError>() {
            source_spec_section = "5.20.7.28";
            if matches!(
                read_quant_error,
                read_quant::CoeffReadQuantError::OverlongGolombPrefix { .. }
            ) {
                return CoeffParseErrorClass::Malformed {
                    spec_section: "6.19.7.24",
                };
            }
        }
        if matches!(
            current.downcast_ref::<BlockSymbolTraceReadError>(),
            Some(BlockSymbolTraceReadError::Cdf(_))
        ) {
            return CoeffParseErrorClass::EntropyState;
        }
        if let Some(core_error) = current.downcast_ref::<CoreError>() {
            return if matches!(core_error, CoreError::UnexpectedEof { .. }) {
                CoeffParseErrorClass::Malformed {
                    spec_section: source_spec_section,
                }
            } else {
                CoeffParseErrorClass::EntropyState
            };
        }
        source = current.source();
    }
    CoeffParseErrorClass::CoefficientState
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NonZeroCoeffEobSymbolInput {
    pub(crate) size: EobPtSize,
    pub(crate) eob_ctx: usize,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CoeffLoopContextError {
    #[error("coefficient context state error: {0}")]
    State(#[from] TileCoeffStateError),
    #[error("coefficient EOB literal read failed for {syntax}: {source}")]
    EobLiteralRead {
        syntax: &'static str,
        #[source]
        source: CoreError,
    },
    #[error("coefficient EOB point {eob_pt} is outside the supported AV2 range 1..=11")]
    InvalidEobPoint { eob_pt: usize },
    #[error("coefficient EOB Pt512 extra value {eob_pt_extra} is reserved by AV2")]
    InvalidPt512EobExtra { eob_pt_extra: u32 },
    #[error("coefficient scan walk requires nonzero EOB, got {eob}")]
    InvalidScanWalkEob { eob: usize },
    #[error("coefficient scan walk EOB {eob} exceeds scan length {scan_len}")]
    ScanWalkEobOutOfRange { eob: usize, scan_len: usize },
    #[error("coefficient FSC scan walk EOB {eob} exceeds segment EOB {seg_eob}")]
    FscScanWalkEobOutOfRange { eob: usize, seg_eob: usize },
}

pub(crate) fn read_nonzero_coeff_eob(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: NonZeroCoeffEobSymbolInput,
) -> Result<usize, CoeffLoopContextError> {
    let rows = cdfs.coeff_rows_mut();
    let ctx = input.eob_ctx;
    #[cfg(feature = "block-evidence")]
    if symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(
            "eob_pt",
            "eob_multi_size,eob_ctx",
            [input.size as u16, ctx as u16, 0],
        ));
    }
    let eob_pt_symbol = match input.size {
        EobPtSize::Pt16 => read_row(symbols, row_at(rows.eob_pt_16(), ctx)),
        EobPtSize::Pt32 => read_row(symbols, row_at(rows.eob_pt_32(), ctx)),
        EobPtSize::Pt64 => read_row(symbols, row_at(rows.eob_pt_64(), ctx)),
        EobPtSize::Pt128 => read_row(symbols, row_at(rows.eob_pt_128(), ctx)),
        EobPtSize::Pt256 => read_row(symbols, row_at(rows.eob_pt_256(), ctx)),
        EobPtSize::Pt512 => read_row(symbols, row_at(rows.eob_pt_512(), ctx)),
        EobPtSize::Pt1024 => read_row(symbols, row_at(rows.eob_pt_1024(), ctx)),
    } as u8;
    if eob_pt_symbol < 2 {
        return Ok(usize::from(eob_pt_symbol) + 1);
    }
    let eob_pt = if eob_pt_symbol < 7 {
        usize::from(eob_pt_symbol) + 1
    } else {
        let eob_pt_extra_width = eob_pt_extra_width(input.size, eob_pt_symbol);
        let eob_pt_extra = read_eob_literal(symbols, eob_pt_extra_width, "eob_pt_extra")?;
        checked_resolved_eob_pt(input.size, eob_pt_symbol, eob_pt_extra_width, eob_pt_extra)?
    };

    #[cfg(feature = "block-evidence")]
    if symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(
            "eob_extra",
            "",
            [0; 3],
        ));
    }
    let eob_extra = read_row(symbols, rows.eob_extra()) != 0;
    if eob_pt > MAX_NONZERO_EOB_PT {
        return Err(CoeffLoopContextError::InvalidEobPoint { eob_pt });
    }
    let width = eob_pt - 3;
    let eob_extra_bits = read_eob_literal(symbols, width as u32, "eob_extra_bit")? as usize;
    Ok(1 + ((2 + usize::from(eob_extra)) << width) + eob_extra_bits)
}

const fn eob_pt_size(eob_multisize: usize) -> EobPtSize {
    const SIZES: [EobPtSize; 7] = [
        EobPtSize::Pt16,
        EobPtSize::Pt32,
        EobPtSize::Pt64,
        EobPtSize::Pt128,
        EobPtSize::Pt256,
        EobPtSize::Pt512,
        EobPtSize::Pt1024,
    ];
    SIZES[if eob_multisize < 6 { eob_multisize } else { 6 }]
}

pub(crate) fn eob_context(plane: usize, is_inter: bool) -> usize {
    if plane > 0 { 2 } else { usize::from(is_inter) }
}

fn eob_pt_extra_width(size: EobPtSize, eob_pt_symbol: u8) -> u32 {
    match (size, eob_pt_symbol) {
        (EobPtSize::Pt256, 7) => 1,
        (EobPtSize::Pt512 | EobPtSize::Pt1024, 7) => 2,
        _ => 0,
    }
}

fn resolved_eob_pt(eob_pt_symbol: u8, eob_pt_extra_width: u32, eob_pt_extra: u32) -> usize {
    if eob_pt_extra_width == 0 {
        usize::from(eob_pt_symbol) + 1
    } else {
        8 + eob_pt_extra as usize
    }
}

fn checked_resolved_eob_pt(
    size: EobPtSize,
    eob_pt_symbol: u8,
    eob_pt_extra_width: u32,
    eob_pt_extra: u32,
) -> Result<usize, CoeffLoopContextError> {
    if matches!(size, EobPtSize::Pt512) && eob_pt_extra_width != 0 && eob_pt_extra == 3 {
        return Err(CoeffLoopContextError::InvalidPt512EobExtra { eob_pt_extra });
    }
    Ok(resolved_eob_pt(
        eob_pt_symbol,
        eob_pt_extra_width,
        eob_pt_extra,
    ))
}

#[expect(
    clippy::inline_always,
    reason = "measured: once or twice per nonzero block"
)]
#[inline(always)]
fn read_eob_literal(
    symbols: &mut SymbolDecoder<'_>,
    width: u32,
    syntax: &'static str,
) -> Result<u32, CoeffLoopContextError> {
    if width == 0 {
        return Ok(0);
    }
    #[cfg(feature = "block-evidence")]
    if symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(syntax, "", [0; 3]));
    }
    let value = symbols
        .read_literal(width)
        .map_err(|source| CoeffLoopContextError::EobLiteralRead { syntax, source })?;
    Ok(value)
}

#[cfg(test)]
#[path = "coeff_loop/max_level_tests.rs"]
mod max_level_tests;

#[cfg(test)]
#[path = "coeff_loop_tests.rs"]
mod tests;
