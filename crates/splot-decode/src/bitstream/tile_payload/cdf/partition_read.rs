// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.2 partition-entry `S()` symbol reads.

use splot_core::Error as CoreError;
use splot_core::symbol::{Symbol, SymbolDecoder};

use super::block_read::BlockSymbolTraceReadError;
use super::{TileCdfError, TileCdfSelector, TileCdfSubset};

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum PartitionEntrySymbolReadError {
        #[error("partition-entry CDF selection failed: {0}")] Cdf(#[from] TileCdfError),
        #[error("partition-entry symbol read failed: {0}")] Symbol(#[from] CoreError),
    }
}

impl TileCdfSubset {
    /// Reads a binary § 5.20.3.2 partition flag through the trusted read of its row.
    #[inline(always)]
    pub(crate) fn read_partition_flag(
        &mut self,
        selector: TileCdfSelector,
        symbols: &mut SymbolDecoder<'_>,
    ) -> Result<bool, PartitionEntrySymbolReadError> {
        use TileCdfSelector as S;
        macro_rules! get2 {
            ($tbl:expr, $p:expr, $c:expr) => {
                $tbl.get_mut($p).and_then(|v| v.get_mut($c))
            };
        }
        let rows = &mut self.rows;
        let row = match selector {
            S::DoSplit {
                plane_start: p,
                ctx: c,
            } => get2!(rows.do_split(), p, c),
            S::DoSquareSplit {
                plane_start: p,
                ctx: c,
            } => get2!(rows.do_square_split(), p, c),
            S::DoExtPartition {
                plane_start: p,
                ctx: c,
            } => get2!(rows.do_ext_partition(), p, c),
            S::RectType {
                plane_start: p,
                ctx: c,
            } => get2!(rows.rect_type(), p, c),
            S::DoUneven4WayPartition {
                plane_start: p,
                ctx: c,
            } => get2!(rows.do_uneven_4way_partition(), p, c),
            _ => None,
        };
        if let Some(row) = row {
            return Ok(symbols.read_trusted(row) != 0);
        }
        Ok(self.read_partition_entry_symbol(selector, symbols)?.get() != 0)
    }

    #[cfg_attr(
        not(debug_assertions),
        expect(clippy::inline_always, reason = "runs for each partition symbol"),
        inline(always)
    )]
    pub(crate) fn read_partition_entry_symbol(
        &mut self,
        selector: TileCdfSelector,
        symbol_decoder: &mut SymbolDecoder<'_>,
    ) -> Result<Symbol, PartitionEntrySymbolReadError> {
        self.read_block_symbol_trace(selector, symbol_decoder)
            .map_err(|e| match e {
                BlockSymbolTraceReadError::Cdf(e) => PartitionEntrySymbolReadError::Cdf(e),
                BlockSymbolTraceReadError::Symbol(e) => PartitionEntrySymbolReadError::Symbol(e),
            })
    }
}

#[cfg(test)]
#[path = "partition_read_tests.rs"]
mod tests;
