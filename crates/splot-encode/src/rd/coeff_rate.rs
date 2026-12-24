// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rates of the § 5.20.7.27 `coeffs()` syntax, priced by running the writer's
//! own walk into a [`RateSink`], and the CDF-backed RDOQ rate model.

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock};
use crate::symbol_encoder::{SymbolSink, adapt_cdf_u16, adapt_cdf_u16_arity, adapt_row4};
use crate::write::WriteResult;
use splot_core::symbol::{Symbol, row_word};

use super::{
    Bits, fill_row_costs_n, row_costs, symbol_cost, symbol_cost_n, symbol_cost_row4, unary_cost,
};
use crate::kernels::rdoq::{BASE_SYMBOLS, BIT, BR_SYMBOLS, CoeffRates, LevelContext, RdoqBlock};
use crate::tile_writer::coeffs::{adjusted_log2, code_coeffs};
use crate::tile_writer::{Result, TileWriterError};

/// A [`SymbolSink`] that sums the rate of the syntax it receives.
#[derive(Debug, Default)]
pub(crate) struct RateSink {
    /// The rate so far.
    pub(crate) bits: Bits,
    /// Adapts each priced row as coding would, so later symbols in the same
    /// block see the adapted rows.
    adapt: bool,
}

impl RateSink {
    /// Prices symbols with the rows as they stand; the rows do not change.
    pub(crate) const fn frozen() -> Self {
        Self {
            bits: Bits(0),
            adapt: false,
        }
    }

    /// Prices each symbol, then adapts its row like the writer. Restore the
    /// facade after a trial.
    pub(crate) const fn adapting() -> Self {
        Self {
            bits: Bits(0),
            adapt: true,
        }
    }
}

impl SymbolSink for RateSink {
    #[inline]
    fn symbol(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()> {
        self.bits += symbol_cost(cdf, usize::from(value.get()));
        if self.adapt {
            adapt_cdf_u16(cdf, value)?;
        }
        Ok(())
    }

    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn symbol_n<const N: usize>(&mut self, cdf: &mut [u16], value: Symbol) -> WriteResult<()> {
        let symbol = usize::from(value.get());
        if N == 4 && symbol < N && cdf.len() == N + 1 {
            let row = row_word(cdf);
            self.bits += symbol_cost_row4(row, symbol);
            if self.adapt {
                adapt_row4(cdf, row, value.get())?;
            }
            return Ok(());
        }
        self.bits += symbol_cost_n::<N>(cdf, symbol);
        if self.adapt {
            adapt_cdf_u16_arity::<N>(cdf, value)?;
        }
        Ok(())
    }

    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn symbol_coeff_n<const N: usize>(
        &mut self,
        cdf: &mut [u16],
        value: Symbol,
    ) -> WriteResult<()> {
        self.symbol_n::<N>(cdf, value)
    }

    #[inline]
    fn literal_bit(&mut self, _bit: u32) -> WriteResult<()> {
        self.bits += Bits::whole(1);
        Ok(())
    }

    #[inline]
    fn literal(&mut self, _value: u32, bits: u32) -> WriteResult<()> {
        self.bits += Bits::whole(bits);
        Ok(())
    }

    #[inline]
    fn unary(&mut self, value: u32, max_bits: u32) -> WriteResult<()> {
        self.bits += unary_cost(value, max_bits);
        Ok(())
    }
}

/// The rate of the coefficient syntax of `tx` with row-major adjusted `levels`;
/// [`Bits::IMPOSSIBLE`] for a level the writer cannot code.
///
/// # Errors
/// Returns [`TileWriterError::LevelCount`] for a wrong level count and facade errors.
pub(crate) fn block_rate(
    syntax: &mut IntraTileSyntax,
    sink: &mut RateSink,
    tx: &TransformBlock,
    levels: &[i32],
    eob_u_nonzero: bool,
    eob: Option<usize>,
) -> Result<Bits> {
    let start = sink.bits;
    match code_coeffs(syntax, sink, tx, levels, eob_u_nonzero, eob, None) {
        Ok(_) => Ok(Bits(sink.bits.0 - start.0)),
        Err(TileWriterError::LevelOutOfRange(_)) => Ok(Bits::IMPOSSIBLE),
        Err(error) => Err(error),
    }
}

/// The largest rate a [`CdfCoeffRates`] query returns, so RDOQ sums of
/// impossible symbols stay inside `u32`.
const MAX_QUERY_RATE: u64 = 1 << 24;

const EOB_PT_PLAIN_SLOTS: usize = 8;

/// Frozen per-block EOB prefix/skip rate tables for [`CdfCoeffRates::eob`].
struct EobRateCache {
    skip_nonzero: u64,
    skip_zero: u64,
    eob_multisize: u32,
    eob_pt: [u64; EOB_PT_PLAIN_SLOTS],
    eob_extra: Option<Result<[u64; 2]>>,
}

/// [`CoeffRates`] read from the rows the writer will code `tx` with. The rows
/// stay frozen while one block is quantized. Shortcut: V's `all_zero` is priced
/// as if U coded nothing; it becomes exact once RDOQ sees U's `eob`.
pub(crate) struct CdfCoeffRates<'a> {
    syntax: &'a mut IntraTileSyntax,
    tx: &'a TransformBlock,
    rows: &'a mut RowCaches,
    eob_cache: Option<Result<EobRateCache>>,
}

/// The base and `coeff_br` costs of the rows priced while one block is
/// quantized, by row address; each [`CdfCoeffRates`] starts a new generation,
/// so the caches are reused without clearing.
#[derive(Debug)]
pub(crate) struct RowCaches {
    generation: u64,
    base: RowCache<BASE_SYMBOLS>,
    br: RowCache<BR_SYMBOLS>,
}

impl Default for RowCaches {
    fn default() -> Self {
        Self {
            generation: 0,
            base: RowCache([(0, 0, [0; BASE_SYMBOLS]); ROW_SLOTS]),
            br: RowCache([(0, 0, [0; BR_SYMBOLS]); ROW_SLOTS]),
        }
    }
}

/// `(generation, key, costs)` slots.
#[derive(Debug)]
struct RowCache<const N: usize>([(u64, usize, [u32; N]); ROW_SLOTS]);

/// [`RowCache`] slots: a power of two above the rows one block reads.
const ROW_SLOTS: usize = 128;

impl<const N: usize> RowCache<N> {
    /// The costs of `row` from symbol index `first` on.
    fn priced(&mut self, generation: u64, row: Result<&mut [u16]>, first: usize) -> [u32; N] {
        let Ok(row) = row else {
            return [MAX_QUERY_RATE as u32; N];
        };
        let key = row.as_ptr().addr() | first;
        let hash = (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - ROW_SLOTS.ilog2());
        let slot = &mut self.0[hash as usize];
        if (slot.0, slot.1) != (generation, key) {
            let mut out = [MAX_QUERY_RATE as u32; N];
            let filled = if first == 0 && N == 4 {
                fill_row_costs_n::<4>(row, &mut out, MAX_QUERY_RATE as u32)
            } else if first == 1 && N == 4 {
                fill_row_costs_n::<3>(row, &mut out[1..], MAX_QUERY_RATE as u32)
            } else {
                false
            };
            if !filled {
                for (cost, bits) in out[first..].iter_mut().zip(row_costs(row)) {
                    *cost = clamp(bits);
                }
            }
            *slot = (generation, key, out);
        }
        slot.2
    }
}

impl<'a> CdfCoeffRates<'a> {
    pub(crate) fn new(
        syntax: &'a mut IntraTileSyntax,
        tx: &'a TransformBlock,
        rows: &'a mut RowCaches,
    ) -> Self {
        rows.generation += 1;
        Self {
            syntax,
            tx,
            rows,
            eob_cache: None,
        }
    }

    fn init_eob_cache(&mut self) -> Result<EobRateCache> {
        let skip_row = self.syntax.txb_skip_cdf(self.tx, false)?;
        let skip_nonzero = symbol_cost_n::<2>(skip_row, 0).0;
        let skip_zero = symbol_cost_n::<2>(skip_row, 1).0;
        let (log2_w, log2_h) = adjusted_log2(self.tx.tx_size)?;
        let eob_multisize = log2_w + log2_h - 4;
        let eob_pt_row = self.syntax.eob_pt_cdf(self.tx.plane, self.tx.tx_size)?;
        let mut eob_pt = [u64::MAX; EOB_PT_PLAIN_SLOTS];
        for (cost, bits) in eob_pt.iter_mut().zip(row_costs(eob_pt_row)) {
            *cost = bits.0;
        }
        Ok(EobRateCache {
            skip_nonzero,
            skip_zero,
            eob_multisize,
            eob_pt,
            eob_extra: None,
        })
    }
}

fn clamp(bits: Bits) -> u32 {
    bits.0.min(MAX_QUERY_RATE) as u32
}

impl CoeffRates for CdfCoeffRates<'_> {
    fn eob(&mut self, _block: &RdoqBlock<'_>, eob: usize) -> u32 {
        if self.eob_cache.is_none() {
            self.eob_cache = Some(self.init_eob_cache());
        }
        let Some(Ok(cache)) = self.eob_cache.as_mut() else {
            return MAX_QUERY_RATE as u32;
        };
        if eob == 0 {
            return clamp(Bits(cache.skip_zero));
        }
        let eob_pt = if eob <= 2 {
            eob
        } else {
            (eob - 1).ilog2() as usize + 2
        };
        let symbol = (eob_pt - 1).min(EOB_PT_PLAIN_SLOTS - 1);
        let mut bits = Bits(cache.skip_nonzero) + Bits(cache.eob_pt[symbol]);
        if cache.eob_multisize >= 4 && symbol == EOB_PT_PLAIN_SLOTS - 1 {
            let extra_bits = if cache.eob_multisize == 4 { 1 } else { 2 };
            bits += Bits::whole(extra_bits);
        }
        if eob_pt >= 3 {
            let extra_res = if let Some(res) = &cache.eob_extra {
                res
            } else {
                let computed = self
                    .syntax
                    .eob_extra_cdf()
                    .map(|row| [symbol_cost_n::<2>(row, 0).0, symbol_cost_n::<2>(row, 1).0])
                    .map_err(TileWriterError::from);
                cache.eob_extra.insert(computed)
            };
            let Ok(extra) = extra_res else {
                return MAX_QUERY_RATE as u32;
            };
            let offset = eob - ((1 << (eob_pt - 2)) + 1);
            let high = eob_pt - 3;
            bits += Bits(extra[(offset >> high) & 1]) + Bits::whole(high as u32);
        }
        clamp(bits)
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        let (plane, tx_size) = (self.tx.plane, self.tx.tx_size);
        if ctx.is_last {
            let shape = adjusted_log2(tx_size).map(|(w, h)| (w, 1usize << h));
            let row = shape.and_then(|shape| {
                Ok(self
                    .syntax
                    .coeff_base_eob_cdf(plane, tx_size, ctx.c, shape, ctx.is_lf)?)
            });
            self.rows.base.priced(self.rows.generation, row, 1)
        } else {
            let row = self
                .syntax
                .coeff_base_cdf(
                    ctx.levels,
                    plane,
                    tx_size,
                    (ctx.row, ctx.col, ctx.c),
                    ctx.is_lf,
                )
                .map_err(TileWriterError::from);
            self.rows.base.priced(self.rows.generation, row, 0)
        }
    }

    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        let row = self
            .syntax
            .coeff_br_cdf(ctx.levels, self.tx.plane, (ctx.row, ctx.col), ctx.is_lf)
            .map_err(TileWriterError::from);
        self.rows.br.priced(self.rows.generation, row, 0)
    }

    fn sign(&mut self, ctx: &LevelContext<'_>) -> u32 {
        match self
            .syntax
            .sign_cdf(self.tx, ctx.levels, (ctx.row, ctx.col))
        {
            Ok(Some(row)) => clamp(Bits(
                (symbol_cost_n::<2>(row, 0).0 + symbol_cost_n::<2>(row, 1).0) / 2,
            )),
            Ok(None) => BIT,
            Err(_) => MAX_QUERY_RATE as u32,
        }
    }
}
