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
use splot_recon::{ReconError, TransformClass};

use super::cdf::block_read::{BlockSymbolTraceReadError, read_row, row_at};
use super::cdf::{EobPtSize, TileCdfSubset};
use super::coeff_state::TileCoeffStateError;
use super::general_intra_residual::GeneralIntraResidualError;

pub(crate) mod fsc_block;
pub(crate) mod ordinary_pass;
pub mod quant_state;
pub mod read_quant;
pub mod sign_symbol;
pub(crate) mod transform_block;

const EOB_MULTISIZE_OFFSET: usize = 4;
const MAX_NONZERO_EOB_PT: usize = 11;
const TX_SIZES: usize = 25;

pub_structs! {
    /// Coefficient geometry of one `TxSize` (§ 7.13.3, § 5.20.7.27).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TxGeometry {
        pub(crate) scan_offset: u16, pub(crate) w4: u8, pub(crate) h4: u8,
        pub(crate) width: u8, pub(crate) height: u8, pub(crate) width_log2: u8,
        pub(crate) height_log2: u8, pub(crate) size_ctx: u8, pub eob_size: EobPtSize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffScanEntry { scan_index: usize, pos: usize, row: usize, col: usize }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct NonZeroCoeffBlockStart { eob_read: usize, tx: &'static TxGeometry }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffMaxLevelConfig { pub plane: usize, pub tx_class: TransformClass, pub is_hidden: bool }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct NonZeroCoeffEobSymbolInput { pub(crate) size: EobPtSize, pub(crate) eob_ctx: usize }
}

error_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CoeffParseErrorClass {
        Allocation, Malformed { spec_section: &'static str }, EntropyState, CoefficientState,
    }
}

/// [`TxGeometry`] by `TxSize`.
pub static TX_GEOMETRY: [TxGeometry; TX_SIZES] = {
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
        let adj = ADJUSTED_TX_SIZE[tx_size] as usize;
        let (wl, hl) = (TX_WIDTH_LOG2[adj], TX_HEIGHT_LOG2[adj]);
        out[tx_size] = TxGeometry {
            scan_offset: transform_block::scan_shape_offset(wl as usize - 2, hl as usize - 2)
                as u16,
            w4: (TX_WIDTH[tx_size] >> 2) as u8,
            h4: (TX_HEIGHT[tx_size] >> 2) as u8,
            width: TX_WIDTH[adj] as u8,
            height: TX_HEIGHT[adj] as u8,
            width_log2: wl as u8,
            height_log2: hl as u8,
            size_ctx: ((TX_SIZE_SQR[tx_size] + TX_SIZE_SQR_UP[tx_size] + 1) >> 1) as u8,
            eob_size: eob_pt_size(wl as usize + hl as usize - EOB_MULTISIZE_OFFSET),
        };
        tx_size += 1;
    }
    out
};

impl CoeffScanEntry {
    pub_getters! {
        "Creates a scan entry." const fn new(scan_index: usize, pos: usize, row: usize, col: usize) -> Self => Self { scan_index, pos, row, col };
        "Scan order index." #[must_use] const fn scan_index(self) -> usize => self.scan_index;
    }
    crate_getters! {
        #[must_use] pub(crate) const fn pos(self) -> usize => self.pos;
        #[must_use] pub(crate) const fn row(self) -> usize => self.row;
        #[must_use] pub(crate) const fn col(self) -> usize => self.col;
    }
}

impl NonZeroCoeffBlockStart {
    crate_getters! {
        #[must_use] pub(crate) const fn eob_read(&self) -> usize => self.eob_read;
        #[must_use] pub(crate) const fn tx(&self) -> &'static TxGeometry => self.tx;
        #[must_use] pub(crate) const fn coeff_count(&self) -> usize => self.tx.width as usize * self.tx.height as usize;
    }
}

crate_getters! {
    pub(crate) fn read_nonzero_coeff_block_start(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, tx: &'static TxGeometry, plane: usize, is_inter: bool) -> Result<NonZeroCoeffBlockStart, GeneralIntraResidualError> =>
        Ok(NonZeroCoeffBlockStart { eob_read: read_nonzero_coeff_eob(cdfs, symbols, NonZeroCoeffEobSymbolInput { size: tx.eob_size, eob_ctx: eob_context(plane, is_inter) })?, tx });
    pub fn derive_coeff_max_level(entry: CoeffScanEntry, config: CoeffMaxLevelConfig) -> u32 =>
        if config.is_hidden && entry.scan_index() == 0 { NUM_BASE_LEVELS + 1 } else { visible_max_level(coeff_is_low_frequency(entry, config.plane, config.tx_class), config.plane) };
    /// `maxLevel` of a coefficient whose level parity is not hidden.
    pub const fn visible_max_level(is_lf: bool, plane: usize) -> u32 => match (is_lf, plane == 0) {
        (true, true) => LF_NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1,
        (true, false) => LF_NUM_BASE_LEVELS + 1,
        (false, _) => NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1,
    };
    pub fn coeff_is_low_frequency(entry: CoeffScanEntry, plane: usize, tx_class: TransformClass) -> bool {
        let coord = match tx_class { TransformClass::TwoD => entry.row().saturating_add(entry.col()), TransformClass::Horizontal => entry.col(), TransformClass::Vertical => entry.row() };
        coord < match (tx_class, plane == 0) { (TransformClass::TwoD, true) => 4, (TransformClass::Horizontal | TransformClass::Vertical, true) => 2, (_, false) => 1 }
    }
    const fn eob_pt_size(ms: usize) -> EobPtSize {
        const S: [EobPtSize; 7] = [EobPtSize::Pt16, EobPtSize::Pt32, EobPtSize::Pt64, EobPtSize::Pt128, EobPtSize::Pt256, EobPtSize::Pt512, EobPtSize::Pt1024];
        S[if ms < 6 { ms } else { 6 }]
    }
    /// The `tx_class` index of the context tables (2D, horizontal, vertical).
    pub const fn tx_class_index(tx_class: TransformClass) -> usize => match tx_class {
        TransformClass::TwoD => 0, TransformClass::Horizontal => 1, TransformClass::Vertical => 2,
    };
    pub fn eob_context(plane: usize, is_inter: bool) -> usize => if plane > 0 { 2 } else { usize::from(is_inter) };
}

pub fn classify_coeff_parse_error(
    error: &GeneralIntraResidualError,
    syntax_spec_section: &'static str,
) -> CoeffParseErrorClass {
    use GeneralIntraResidualError as E;
    let core_class = |source: &CoreError, section: &'static str| {
        if matches!(source, CoreError::UnexpectedEof { .. }) {
            CoeffParseErrorClass::Malformed {
                spec_section: section,
            }
        } else {
            CoeffParseErrorClass::EntropyState
        }
    };
    let bst_class = |source: &BlockSymbolTraceReadError, section: &'static str| match source {
        BlockSymbolTraceReadError::Cdf(_) => CoeffParseErrorClass::EntropyState,
        BlockSymbolTraceReadError::Symbol(err) => core_class(err, section),
    };
    match error {
        E::CoeffParseState(TileCoeffStateError::Allocation(_))
        | E::CoeffContextState {
            source: TileCoeffStateError::Allocation(_),
        }
        | E::Reconstruct {
            source: ReconError::WorkspaceAllocationFailed { .. },
        } => CoeffParseErrorClass::Allocation,
        E::InvalidPt512EobExtra { .. } | E::QuantMagnitudeOutOfRange { .. } => {
            CoeffParseErrorClass::Malformed {
                spec_section: "6.19.7.23",
            }
        }
        E::OverlongGolombPrefix { .. } => CoeffParseErrorClass::Malformed {
            spec_section: "6.19.7.24",
        },
        E::CoeffRemainderLiteralRead { source, .. } => core_class(source, "5.20.7.28"),
        E::EobLiteralRead { source, .. }
        | E::CoeffSignLiteralRead { source }
        | E::PaletteLiteral { source, .. } => core_class(source, syntax_spec_section),
        E::CoeffSymbolRead(source)
        | E::TransformPartitionRead { source }
        | E::TransformTypeRead { source }
        | E::PaletteSymbolRead { source } => bst_class(source, syntax_spec_section),
        _ => CoeffParseErrorClass::CoefficientState,
    }
}

pub(crate) fn read_nonzero_coeff_eob(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: NonZeroCoeffEobSymbolInput,
) -> Result<usize, GeneralIntraResidualError> {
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
    let sym = match input.size {
        EobPtSize::Pt16 => read_row(symbols, row_at(rows.eob_pt_16(), ctx)),
        EobPtSize::Pt32 => read_row(symbols, row_at(rows.eob_pt_32(), ctx)),
        EobPtSize::Pt64 => read_row(symbols, row_at(rows.eob_pt_64(), ctx)),
        EobPtSize::Pt128 => read_row(symbols, row_at(rows.eob_pt_128(), ctx)),
        EobPtSize::Pt256 => read_row(symbols, row_at(rows.eob_pt_256(), ctx)),
        EobPtSize::Pt512 => read_row(symbols, row_at(rows.eob_pt_512(), ctx)),
        EobPtSize::Pt1024 => read_row(symbols, row_at(rows.eob_pt_1024(), ctx)),
    } as u8;
    if sym < 2 {
        return Ok(usize::from(sym) + 1);
    }
    let eob_pt = if sym < 7 {
        usize::from(sym) + 1
    } else {
        let extra_w = match (input.size, sym) {
            (EobPtSize::Pt256, 7) => 1,
            (EobPtSize::Pt512 | EobPtSize::Pt1024, 7) => 2,
            _ => 0,
        };
        let extra = read_eob_literal(symbols, extra_w, "eob_pt_extra")?;
        if matches!(input.size, EobPtSize::Pt512) && extra_w != 0 && extra == 3 {
            return Err(GeneralIntraResidualError::InvalidPt512EobExtra {
                eob_pt_extra: extra,
            });
        }
        if extra_w == 0 {
            usize::from(sym) + 1
        } else {
            8 + extra as usize
        }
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
        return Err(GeneralIntraResidualError::InvalidEobPoint { eob_pt });
    }
    let width = eob_pt - 3;
    let bits = read_eob_literal(symbols, width as u32, "eob_extra_bit")? as usize;
    Ok(1 + ((2 + usize::from(eob_extra)) << width) + bits)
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
) -> Result<u32, GeneralIntraResidualError> {
    if width == 0 {
        return Ok(0);
    }
    #[cfg(feature = "block-evidence")]
    if symbols.observes_entropy() {
        symbols.annotate_entropy(splot_core::symbol::EntropySyntax::new(syntax, "", [0; 3]));
    }
    symbols
        .read_literal(width)
        .map_err(|source| GeneralIntraResidualError::EobLiteralRead { syntax, source })
}

#[cfg(test)]
#[path = "coeff_loop/max_level_tests.rs"]
mod max_level_tests;
#[cfg(test)]
#[path = "coeff_loop_tests.rs"]
mod tests;
