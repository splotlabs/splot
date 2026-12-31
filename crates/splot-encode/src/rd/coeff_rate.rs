// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rates of the § 5.20.7.27 `coeffs()` syntax, priced by running the writer's
//! own walk into a [`RateSink`], and the CDF-backed RDOQ rate model.

use crate::encoder_syntax::{
    CoeffLevels, IntraTileSyntax, TCQ_STATES, TransformBlock, TxType, fsc_tx_size_ctx,
    tcq_quantizer,
};
use crate::symbol_encoder::{SymbolSink, adapt_cdf_u16, adapt_cdf_u16_arity, adapt_row4};
use crate::write::WriteResult;
use splot_core::symbol::{Symbol, row_word};
use splot_decode::codec_shared::tile_payload::cdf::coeff_context::{
    CoeffBaseSelection, coeff_base_eob_ctx,
};
use splot_decode::codec_shared::tile_payload::cdf::{CoeffBaseRow, CoeffCdfRows, CoeffCdfSelector};
use splot_decode::codec_shared::tile_payload::coeff_loop::tx_class_index;
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    LumaTransformTypeContext, txb_skip_tx_size_ctx,
};

use super::{
    Bits, fill_row_costs_n, row_costs, symbol_cost, symbol_cost_n, symbol_cost_row4, unary_cost,
};
use crate::kernels::rdoq::{
    BASE_SYMBOLS, BIT, BR_SYMBOLS, CoeffRates, FscCosts, LevelContext, RdoqBlock,
};
use crate::tile_writer::coeffs::{adjusted_log2, code_coeffs, coded_fsc_levels, write_symbol};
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

    pub(crate) const fn is_frozen(&self) -> bool {
        !self.adapt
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
    fn try_rate_bits(&mut self) -> Option<(&mut u64, bool)> {
        Some((&mut self.bits.0, self.adapt))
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

    fn rate(&self) -> u64 {
        self.bits.0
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
    let coded = if sink.is_frozen() {
        syntax.without_cdf_journal(|syntax| {
            code_coeffs(syntax, sink, tx, levels, eob_u_nonzero, eob, None)
        })
    } else {
        code_coeffs(syntax, sink, tx, levels, eob_u_nonzero, eob, None)
    };
    match coded {
        Ok(_) => Ok(Bits(sink.bits.0 - start.0)),
        Err(TileWriterError::LevelOutOfRange(_)) => Ok(Bits::IMPOSSIBLE),
        Err(error) => Err(error),
    }
}

/// [`block_rate`] of a luma block with `levels`, which end at `eob`, whose syntax
/// without the type costs `untyped`.
///
/// # Errors
/// Returns the facade errors of the type rows.
pub(crate) fn typed_rate(
    syntax: &mut IntraTileSyntax,
    tx: &TransformBlock,
    (levels, eob): (&[i32], usize),
    untyped: Bits,
) -> Result<Bits> {
    let mut sink = RateSink::frozen();
    if eob > 0 {
        let eob = if syntax.uses_fsc(tx) {
            coded_fsc_levels(tx, levels)?
        } else {
            eob
        };
        syntax.without_cdf_journal(|syntax| {
            syntax.code_luma_tx_type(tx, eob, |cdf, value| write_symbol(&mut sink, cdf, value))
        })?;
    }
    Ok(untyped + sink.bits)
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

/// Luma transform-type and IST eligibility and frozen symbol rates by `eob`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EobPolicy {
    pub(crate) eob_1_allowed: bool,
    pub(crate) type_cost_eob1: u32,
    pub(crate) type_cost_gt1: [u32; 3],
    pub(crate) tx_width_log2: u32,
    pub(crate) max_diag: usize,
    pub(crate) is_inter_luma: bool,
    pub(crate) ist_cost: u32,
    pub(crate) ist_min_eob: usize,
    pub(crate) ist_max_eob: usize,
    pub(crate) ist_required: bool,
}

impl EobPolicy {
    /// Unconstrained policy with zero transform-type and IST costs.
    pub(crate) const UNCONSTRAINED: Self = Self {
        eob_1_allowed: true,
        type_cost_eob1: 0,
        type_cost_gt1: [0; 3],
        tx_width_log2: 0,
        max_diag: 0,
        is_inter_luma: false,
        ist_cost: 0,
        ist_min_eob: usize::MAX,
        ist_max_eob: 0,
        ist_required: false,
    };

    /// Frozen transform-type and IST symbol cost for `eob`, or `None` when
    /// the block cannot legally code `eob`.
    pub(crate) const fn cost_for_eob(&self, eob: usize) -> Option<u32> {
        if eob == 0 {
            return Some(0);
        }
        let ist_active = eob >= self.ist_min_eob && eob <= self.ist_max_eob;
        if self.ist_required && !ist_active {
            return None;
        }
        if eob == 1 {
            return if self.eob_1_allowed {
                Some(self.type_cost_eob1)
            } else {
                None
            };
        }
        let ctx = if self.is_inter_luma {
            let p = eob - 1;
            let eoby = p >> self.tx_width_log2;
            let diag = (p - (eoby << self.tx_width_log2)) + eoby;
            if diag < 2 {
                1
            } else if diag > self.max_diag {
                2
            } else {
                0
            }
        } else {
            0
        };
        let ist = if ist_active { self.ist_cost } else { 0 };
        Some(self.type_cost_gt1[ctx] + ist)
    }

    /// Minimum of [`Self::cost_for_eob`] over `1..=max_eob`, or `None` when none is legal.
    pub(crate) fn min_cost(&self, max_eob: usize) -> Option<u32> {
        let lo = if self.ist_required {
            self.ist_min_eob.max(1)
        } else {
            1
        };
        let hi = if self.ist_required {
            max_eob.min(self.ist_max_eob)
        } else {
            max_eob
        };
        if lo > hi {
            return None;
        }
        if !self.is_inter_luma {
            let mut best = (lo == 1 && self.eob_1_allowed).then_some(self.type_cost_eob1);
            if hi >= 2 {
                let ist = if lo.max(2) < self.ist_min_eob || hi > self.ist_max_eob {
                    0
                } else {
                    self.ist_cost
                };
                let gt1 = self.type_cost_gt1[0] + ist;
                best = Some(best.map_or(gt1, |b| b.min(gt1)));
            }
            return best;
        }
        let mut best = (lo == 1).then(|| self.cost_for_eob(1)).flatten();
        let start = lo.max(2);
        if start > hi {
            return best;
        }
        let shift = self.tx_width_log2;
        let mask = (1usize << shift) - 1;
        let diag = |p: usize| (p & mask) + (p >> shift);
        let mut consider_span = |a: usize, b: usize, ist: u32| {
            if a > b {
                return;
            }
            let (pa, pb) = (a - 1, b - 1);
            let (ra, rb) = (pa >> shift, pb >> shift);
            let min_d = if ra == rb {
                diag(pa)
            } else {
                diag(pa).min(ra + 1)
            };
            let prev_end = (pb & !mask).saturating_sub(1);
            let max_d = if prev_end >= pa {
                diag(pb).max(diag(prev_end))
            } else {
                diag(pb)
            };
            let mut update = |ctx: usize| {
                let c = self.type_cost_gt1[ctx] + ist;
                best = Some(best.map_or(c, |m| m.min(c)));
            };
            if min_d < 2 {
                update(1);
            }
            if min_d <= self.max_diag && max_d >= 2 {
                update(0);
            }
            if max_d > self.max_diag {
                update(2);
            }
        };
        if self.ist_min_eob <= self.ist_max_eob {
            consider_span(
                start.max(self.ist_min_eob),
                hi.min(self.ist_max_eob),
                self.ist_cost,
            );
            if !self.ist_required {
                consider_span(start, hi.min(self.ist_min_eob.saturating_sub(1)), 0);
                consider_span(start.max(self.ist_max_eob.saturating_add(1)), hi, 0);
            }
        } else if !self.ist_required {
            consider_span(start, hi, 0);
        }
        best
    }
}

/// [`CoeffRates`] read from the rows the writer will code `tx` with. The rows
/// stay frozen until [`RowCaches::invalidate`]. Defaults to
/// `eob_u_nonzero = false` and [`EobPolicy::UNCONSTRAINED`].
pub(crate) struct CdfCoeffRates<'a> {
    syntax: &'a mut IntraTileSyntax,
    tx: &'a TransformBlock,
    tx_size_ctx: usize,
    eob_u_nonzero: bool,
    eob_policy: EobPolicy,
    parity_hiding: bool,
    rows: &'a mut RowCaches,
    was_recording: bool,
}

impl Drop for CdfCoeffRates<'_> {
    #[inline]
    fn drop(&mut self) {
        self.syntax.set_cdf_journal_recording(self.was_recording);
    }
}

/// Frozen tile header symbol costs and truncation lower bound for IST evaluation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IstHeaderCosts {
    pub(crate) sec_delta: [i32; 4],
    pub(crate) mps: [u32; 7],
    pub(crate) min_floor_bits: u32,
}

/// Cached `(tx_set, tx_size_sqr)` key and per-diagonal-context inter luma type costs.
pub(crate) type InterTxTypeCosts = [[u32; 16]; 3];

/// Cached coefficient base, base-range, and EOB symbol costs for Level-0 model ranking.
pub(crate) struct ProxyCoeffTables {
    pub(crate) base: [[[u32; BASE_SYMBOLS]; 3]; 5],
    pub(crate) br: [[[u32; BR_SYMBOLS]; 3]; 2],
    pub(crate) eob: [[u32; BASE_SYMBOLS]; 2],
}

/// The symbol costs of the rows priced for one transform block. Each quantization
/// of that block reads them, until [`Self::invalidate`]; another block starts
/// a new generation, so the tables are reused without clearing.
pub(crate) struct RowCaches {
    generation: u64,
    /// The plane, position, size, and `eob_u_nonzero` of the block.
    block: Option<(usize, usize, usize, usize, bool)>,
    eob: Option<Result<EobRateCache>>,
    dc_signs: Option<[u32; 2]>,
    hidden_dc_signs: Option<[u32; 2]>,
    fsc: Option<FscCosts>,
    /// Cached intra luma `tx_type` symbol costs by `(tx_size, tx_set, context)`.
    pub(crate) intra_tx_costs: Option<((usize, usize, LumaTransformTypeContext), [u32; 16])>,
    /// Cached inter luma `tx_type` symbol costs across all 3 `diag_ctx` values by `(tx_set, tx_size_sqr)`.
    pub(crate) inter_tx_costs: Option<((usize, usize), InterTxTypeCosts)>,
    /// Cached frozen IST header costs by `(generation, tx_type, ist_probe, is_inter)`.
    pub(crate) ist_header: Option<(u64, TxType, usize, bool, IstHeaderCosts)>,
    /// By [`base_index`] or, for `coeff_base_eob`, from [`EOB_ROWS`] on.
    base: [RowCosts<BASE_SYMBOLS>; 1 << u8::BITS],
    /// By [`br_index`].
    br: [RowCosts<BR_SYMBOLS>; BR_ROWS],
    /// The `coeff_base` rows of the trellis in context order, by band and `2 * symbol + quantizer`.
    base_bands: [BandCosts<{ 2 * BASE_SYMBOLS }>; BASE_BANDS.len()],
    /// The `coeff_br` rows of the trellis, by symbol; the last entry is the cost of no symbol.
    br_bands: [BandCosts<{ BR_SYMBOLS + 1 }>; BR_BANDS],
}

/// The costs of the rows of consecutive contexts, one vector over the contexts for each symbol.
/// The last lane is not a context: its high byte is always zero.
#[derive(Clone, Copy, Debug)]
#[repr(C, align(16))]
pub(crate) struct BandCosts<const N: usize>(pub(crate) [[u16; BAND_LANES]; N]);

/// The lanes of a [`BandCosts`] vector.
const BAND_LANES: usize = 8;
/// The cost of the first symbols of a row without a price; no symbol costs that much.
pub(crate) const UNPRICED: u16 = u16::MAX;

impl<const N: usize> BandCosts<N> {
    /// Drops the prices, which the first `rows` vectors tell.
    fn clear(&mut self, rows: usize) {
        let mut unpriced = [UNPRICED; BAND_LANES];
        unpriced[BAND_LANES - 1] = 0;
        self.0[..rows].fill(unpriced);
    }

    /// Sets the costs in context `lane`, those of symbol `s` in the vector `first + stride * s`.
    fn set(&mut self, lane: usize, costs: &[u32], (first, stride): (usize, usize)) {
        for (row, &cost) in self.0[first..].iter_mut().step_by(stride).zip(costs) {
            row[lane] = cost.min(u32::from(UNPRICED) - 1) as u16;
        }
    }
}

/// The symbol costs of one row, valid in one generation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RowCosts<const N: usize> {
    generation: u64,
    pub(crate) costs: [u32; N],
}

impl<const N: usize> RowCosts<N> {
    const UNPRICED: Self = Self {
        generation: 0,
        costs: [0; N],
    };
}

impl Default for RowCaches {
    fn default() -> Self {
        Self {
            generation: 0,
            block: None,
            eob: None,
            dc_signs: None,
            hidden_dc_signs: None,
            fsc: None,
            intra_tx_costs: None,
            inter_tx_costs: None,
            ist_header: None,
            base: [RowCosts::UNPRICED; 1 << u8::BITS],
            br: [RowCosts::UNPRICED; BR_ROWS],
            base_bands: [BandCosts([[0; BAND_LANES]; 2 * BASE_SYMBOLS]); BASE_BANDS.len()],
            br_bands: [BandCosts([[0; BAND_LANES]; BR_SYMBOLS + 1]); BR_BANDS],
        }
    }
}

impl RowCaches {
    /// Drops the prices, because the rows or the contexts can be different now.
    pub(crate) const fn invalidate(&mut self) {
        self.block = None;
        self.intra_tx_costs = None;
        self.inter_tx_costs = None;
        self.ist_header = None;
    }

    /// Synchronizes per-block caches with `tx`, returning `true` if `tx` matches the active block.
    pub(crate) fn sync_block(&mut self, tx: &TransformBlock) -> bool {
        let same = self
            .block
            .is_some_and(|(p, x, y, s, _)| (p, x, y, s) == (tx.plane, tx.x, tx.y, tx.tx_size));
        if !same {
            self.generation += 1;
            self.eob = None;
            self.dc_signs = None;
            self.hidden_dc_signs = None;
            self.fsc = None;
            self.ist_header = None;
            self.block = Some((tx.plane, tx.x, tx.y, tx.tx_size, false));
            self.base_bands.iter_mut().for_each(|band| band.clear(2));
            self.br_bands.iter_mut().for_each(|band| band.clear(1));
        }
        same
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }
}

/// The contexts of the low-frequency `coeff_base` rows, the first of a plane type.
const LF_CONTEXTS: usize = 33;
/// The `coeff_base` contexts of both regions, which the hidden-parity ones follow.
const VISIBLE_CONTEXTS: usize = LF_CONTEXTS + 20;
/// The first `coeff_base_eob` row in [`RowCaches::base`].
const EOB_ROWS: usize = 2 * (VISIBLE_CONTEXTS + 5);
/// The contexts of the low-frequency `coeff_br` rows of luma, the first ones.
const BR_LF_CONTEXTS: usize = 14;
/// The `coeff_br` rows, rounded up to a power of two.
const BR_ROWS: usize = 32;
/// The first context of the `coeff_base` bands of luma after the first diagonal, as in
/// [`CdfCoeffRates::luma_base`].
const BASE_BANDS: [usize; 5] = [9, 16, LF_CONTEXTS, LF_CONTEXTS + 5, LF_CONTEXTS + 10];
/// The contexts of a `coeff_br` band.
const BR_BAND: usize = 7;
/// The `coeff_br` bands of luma: low-frequency DC, low-frequency AC and high-frequency.
const BR_BANDS: usize = 3;

/// The place of a `coeff_base` row in [`RowCaches::base`]: twice its context,
/// high-frequency contexts after low-frequency ones, plus its TCQ quantizer.
/// The planes of one block are of one type, so both types share the places.
const fn base_index(selection: CoeffBaseSelection, quantizer: usize) -> usize {
    use CoeffBaseSelection as S;
    let context = match selection {
        S::Lf { ctx } | S::LfUv { ctx } => ctx,
        S::Hf { ctx } | S::Uv { ctx } => LF_CONTEXTS + ctx,
        S::Ph { ctx } => VISIBLE_CONTEXTS + ctx,
    };
    2 * context + quantizer
}

/// The place of a `coeff_br` row in [`RowCaches::br`].
const fn br_index(is_lf: bool, ctx: usize) -> usize {
    if is_lf { ctx } else { BR_LF_CONTEXTS + ctx }
}

impl<'a> CdfCoeffRates<'a> {
    pub(crate) fn new(
        syntax: &'a mut IntraTileSyntax,
        tx: &'a TransformBlock,
        rows: &'a mut RowCaches,
    ) -> Self {
        rows.sync_block(tx);
        let was_recording = syntax.set_cdf_journal_recording(false);
        Self {
            syntax,
            tx,
            tx_size_ctx: txb_skip_tx_size_ctx(tx.tx_size),
            eob_u_nonzero: false,
            eob_policy: EobPolicy::UNCONSTRAINED,
            parity_hiding: false,
            rows,
            was_recording,
        }
    }

    /// Sets whether parity hiding may trigger on this luma block.
    pub(crate) const fn with_parity_hiding(mut self, parity_hiding: bool) -> Self {
        self.parity_hiding = parity_hiding;
        self
    }

    /// Sets whether the U plane at this block position is nonzero (for V's `all_zero` context).
    pub(crate) const fn with_eob_u(mut self, eob_u_nonzero: bool) -> Self {
        self.eob_u_nonzero = eob_u_nonzero;
        self
    }

    /// Sets the luma transform-type and IST EOB policy for this block.
    pub(crate) const fn with_eob_policy(mut self, policy: EobPolicy) -> Self {
        self.eob_policy = policy;
        self
    }

    fn init_eob_cache(&mut self) -> Result<EobRateCache> {
        let skip_row = self.syntax.txb_skip_cdf(self.tx, self.eob_u_nonzero)?;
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

    /// Prices the `coeff_base` row of `selection` into its place `index`.
    fn price_base(&mut self, index: usize, selection: CoeffBaseSelection, quantizer: usize) {
        const MAX: u32 = MAX_QUERY_RATE as u32;
        let mut costs = [MAX; BASE_SYMBOLS];
        let rows = self.syntax.coeff_rows_to_price();
        match rows.base_row(selection, self.tx_size_ctx, quantizer) {
            Ok(CoeffBaseRow::Base(row)) => fill_row_costs_n::<4>(row, &mut costs, MAX),
            Ok(CoeffBaseRow::Lf(row)) => fill_row_costs_n::<6>(row, &mut costs, MAX),
            Err(_) => false,
        };
        let generation = self.rows.generation;
        self.rows.base[index] = RowCosts { generation, costs };
    }

    /// The costs of the `coeff_base` levels of luma coefficients of class 2D by
    /// `2 * ctx + quantizer`, where [`LF_CONTEXTS`] is added to the `ctx` of a
    /// high-frequency one. Only the rows `used` are valid.
    #[inline]
    pub(crate) fn luma_base(
        &mut self,
        used: [u8; TCQ_STATES],
    ) -> &[RowCosts<BASE_SYMBOLS>; 1 << u8::BITS] {
        for index in used {
            if self.rows.base[usize::from(index)].generation != self.rows.generation {
                self.price_luma_base(usize::from(index));
            }
        }
        &self.rows.base
    }

    #[cold]
    fn price_luma_base(&mut self, index: usize) {
        let (ctx, quantizer) = (index / 2, index % 2);
        let selection = match ctx.checked_sub(LF_CONTEXTS) {
            Some(ctx) => CoeffBaseSelection::Hf { ctx },
            None => CoeffBaseSelection::Lf { ctx },
        };
        self.price_base(index, selection, quantizer);
    }

    pub(crate) fn proxy_coeff_tables(&mut self) -> ProxyCoeffTables {
        let mut luma = |idx: u8| self.luma_base([idx; TCQ_STATES])[usize::from(idx)].costs;
        let lf_2d = [luma(32), luma(36), luma(40)];
        let hf_near_2d = [luma(66), luma(70), luma(74)];
        let hf_far_2d = [luma(86), luma(90), luma(94)];
        let lf_1d = [luma(56), luma(60), luma(64)];
        let hf_1d = [luma(96), luma(100), luma(104)];
        let br_lf = [
            *self.br_in(true, 7),
            *self.br_in(true, 10),
            *self.br_in(true, 13),
        ];
        let br_hf = [
            *self.br_in(false, 0),
            *self.br_in(false, 3),
            *self.br_in(false, 6),
        ];
        let eob_lf = *self.base_eob(2, true);
        let eob_hf = *self.base_eob(2, false);
        ProxyCoeffTables {
            base: [lf_2d, hf_near_2d, hf_far_2d, lf_1d, hf_1d],
            br: [br_lf, br_hf],
            eob: [eob_lf, eob_hf],
        }
    }

    /// Frozen LF (`c < 4`) and HF (`c >= 4`) `coeff_base(1) + sign` costs in `1/256`-bit (`q8`) units.
    pub(crate) fn ist_base_sign_q8(&mut self) -> [u32; 2] {
        let lf = self.luma_base([32; TCQ_STATES])[32].costs[1];
        let hf = self.luma_base([66; TCQ_STATES])[66].costs[1];
        [lf.saturating_add(BIT), hf.saturating_add(BIT)]
    }

    /// The costs of the `coeff_base` symbols in band `band` of [`BASE_BANDS`]. A row that is
    /// [`UNPRICED`] needs [`Self::price_base_band`] first.
    #[inline]
    pub(crate) fn base_band(&self, band: usize) -> &BandCosts<{ 2 * BASE_SYMBOLS }> {
        &self.rows.base_bands[band]
    }

    /// Prices the rows `used` of band `band`, by twice the context in the band plus the quantizer.
    #[cold]
    pub(crate) fn price_base_band(&mut self, band: usize, used: [u8; TCQ_STATES]) {
        for row in used {
            let (lane, quantizer) = (usize::from(row / 2), usize::from(row % 2));
            if self.rows.base_bands[band].0[quantizer][lane] == UNPRICED {
                let index = 2 * (BASE_BANDS[band] + lane) + quantizer;
                let costs = self.luma_base([index as u8; TCQ_STATES])[index].costs;
                self.rows.base_bands[band].set(lane, &costs, (quantizer, 2));
            }
        }
    }

    /// The costs of the `coeff_br` symbols in band `band`: the rows from `band * 7` on in
    /// [`br_index`] order. A row that is [`UNPRICED`] needs [`Self::price_br_band`] first.
    #[inline]
    pub(crate) fn br_band(&self, band: usize) -> &BandCosts<{ BR_SYMBOLS + 1 }> {
        &self.rows.br_bands[band]
    }

    /// Prices the rows of the contexts `used` of band `band`.
    #[cold]
    pub(crate) fn price_br_band(&mut self, band: usize, used: [u8; TCQ_STATES]) {
        for lane in used.map(usize::from) {
            if self.rows.br_bands[band].0[0][lane] != UNPRICED {
                continue;
            }
            let index = band * BR_BAND + lane;
            let (is_lf, ctx) = match index.checked_sub(BR_LF_CONTEXTS) {
                Some(ctx) => (false, ctx),
                None => (true, index),
            };
            let costs = *self.br_in(is_lf, ctx);
            self.rows.br_bands[band].set(lane, &costs, (0, 1));
        }
    }

    /// The costs of the levels of a last coefficient at scan index `c`; index 0
    /// is not used.
    pub(crate) fn base_eob(&mut self, c: usize, is_lf: bool) -> &[u32; BASE_SYMBOLS] {
        let (plane, tx_size) = (self.tx.plane, self.tx.tx_size);
        let shape = adjusted_log2(tx_size).map_or((0, 0), |(w, h)| (w, 1usize << h));
        let index = EOB_ROWS + 2 * coeff_base_eob_ctx(c, shape.0, shape.1) + usize::from(is_lf);
        let generation = self.rows.generation;
        if self.rows.base[index].generation != generation {
            let mut costs = [MAX_QUERY_RATE as u32; BASE_SYMBOLS];
            if let Ok(row) = self
                .syntax
                .coeff_base_eob_cdf(plane, tx_size, c, shape, is_lf)
            {
                for (cost, bits) in costs[1..].iter_mut().zip(row_costs(row)) {
                    *cost = clamp_rate(bits);
                }
            }
            self.rows.base[index] = RowCosts { generation, costs };
        }
        &self.rows.base[index].costs
    }

    /// The costs of the `coeff_br` symbols in context `ctx`.
    #[inline]
    pub(crate) fn br_in(&mut self, is_lf: bool, ctx: usize) -> &[u32; BR_SYMBOLS] {
        let index = br_index(is_lf, ctx) % BR_ROWS;
        let generation = self.rows.generation;
        if self.rows.br[index].generation != generation {
            let mut costs = [MAX_QUERY_RATE as u32; BR_SYMBOLS];
            let rows = self.syntax.coeff_rows_to_price();
            if let Ok(row) = rows.br_row(self.tx.plane, is_lf, ctx) {
                fill_row_costs_n::<4>(row, &mut costs, MAX_QUERY_RATE as u32);
            }
            self.rows.br[index] = RowCosts { generation, costs };
        }
        &self.rows.br[index].costs
    }

    /// The costs of the levels of an FSC block.
    pub(crate) fn fsc(&mut self) -> Result<FscCosts> {
        if let Some(costs) = &self.rows.fsc {
            return Ok(costs.clone());
        }
        let tx_size_ctx = fsc_tx_size_ctx(self.tx.tx_size)?;
        let rows = self.syntax.coeff_rows_to_price();
        let mut costs = FscCosts::default();
        for (ctx, (base, br)) in costs.base.iter_mut().zip(&mut costs.br).enumerate() {
            *base = fsc_row_costs(rows, CoeffCdfSelector::BaseIdtx { tx_size_ctx, ctx })?;
            *br = fsc_row_costs(rows, CoeffCdfSelector::BrIdtx { tx_size_ctx, ctx })?;
        }
        for (ctx, first) in costs.first.iter_mut().enumerate() {
            *first = fsc_row_costs(rows, CoeffCdfSelector::BaseBob { tx_size_ctx, ctx })?;
        }
        for (ctx, sign) in costs.sign.iter_mut().enumerate() {
            *sign = fsc_row_costs(rows, CoeffCdfSelector::IdtxSign { tx_size_ctx, ctx })?;
        }
        Ok(self.rows.fsc.insert(costs).clone())
    }

    /// The mean cost of the two signs at scan index 0.
    #[cfg(test)]
    pub(crate) fn dc_sign(&mut self) -> u32 {
        let [plus, minus] = self.dc_signs();
        (plus + minus) / 2
    }

    /// The cost of the sign at scan index 0 when `negative`.
    pub(crate) fn dc_sign_for(&mut self, negative: bool) -> u32 {
        self.dc_signs()[usize::from(negative)]
    }

    fn dc_signs(&mut self) -> [u32; 2] {
        *self
            .rows
            .dc_signs
            .get_or_insert_with(|| sign_costs(self.syntax.sign_cdf_origin(self.tx)))
    }

    fn hidden_dc_signs(&mut self, levels: &CoeffLevels) -> [u32; 2] {
        *self
            .rows
            .hidden_dc_signs
            .get_or_insert_with(|| sign_costs(self.syntax.sign_cdf(self.tx, levels, (0, 0))))
    }

    fn sign_pair(&mut self, ctx: &LevelContext<'_>) -> [u32; 2] {
        if ctx.c == 0 {
            return if ctx.levels.hides(0) {
                self.hidden_dc_signs(ctx.levels)
            } else {
                self.dc_signs()
            };
        }
        sign_costs(
            self.syntax
                .sign_cdf(self.tx, ctx.levels, (ctx.row, ctx.col)),
        )
    }
}

/// The costs of the two signs in `row`, or of the sign bit without a row.
fn sign_costs(row: crate::encoder_syntax::Result<Option<&mut [u16]>>) -> [u32; 2] {
    match row {
        Ok(Some(row)) => [0, 1].map(|sign| clamp_rate(symbol_cost_n::<2>(row, sign))),
        Ok(None) => [BIT; 2],
        Err(_) => [MAX_QUERY_RATE as u32; 2],
    }
}

/// The costs of the `N` symbols of an FSC row.
fn fsc_row_costs<const N: usize>(
    rows: &mut CoeffCdfRows,
    selector: CoeffCdfSelector,
) -> Result<[u32; N]> {
    const MAX: u32 = MAX_QUERY_RATE as u32;
    let row = rows
        .row_mut(selector)
        .map_err(|_| TileWriterError::Unsupported("FSC coefficient row"))?;
    let mut costs = [MAX; N];
    fill_row_costs_n::<N>(row, &mut costs, MAX);
    Ok(costs)
}

pub(crate) fn clamp_rate(bits: Bits) -> u32 {
    bits.0.min(MAX_QUERY_RATE) as u32
}

impl CoeffRates for CdfCoeffRates<'_> {
    fn eob(&mut self, _block: &RdoqBlock<'_>, eob: usize) -> u32 {
        let key = Some((
            self.tx.plane,
            self.tx.x,
            self.tx.y,
            self.tx.tx_size,
            self.eob_u_nonzero,
        ));
        if self.rows.block != key || self.rows.eob.is_none() {
            self.rows.block = key;
            self.rows.eob = Some(self.init_eob_cache());
        }
        let Some(Ok(cache)) = self.rows.eob.as_mut() else {
            return MAX_QUERY_RATE as u32;
        };
        if eob == 0 {
            return clamp_rate(Bits(cache.skip_zero));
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
        clamp_rate(bits)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: RDOQ prices each coefficient"
    )]
    #[inline(always)]
    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        if ctx.is_last {
            return *self.base_eob(ctx.c, ctx.is_lf);
        }
        let levels = ctx.levels;
        let class = tx_class_index(levels.tx_class());
        let at = (ctx.row, ctx.col, ctx.c);
        let selection = levels.base_selection((self.tx.plane, class), at, ctx.is_lf);
        let quantizer = levels.tcq_state().map_or(0, tcq_quantizer);
        let index = base_index(selection, quantizer);
        if self.rows.base[index].generation != self.rows.generation {
            self.price_base(index, selection, quantizer);
        }
        self.rows.base[index].costs
    }

    #[inline]
    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        let context = ctx
            .levels
            .br_context(self.tx.plane, (ctx.row, ctx.col), ctx.is_lf);
        *self.br_in(ctx.is_lf, context)
    }

    fn sign(&mut self, ctx: &LevelContext<'_>) -> u32 {
        let [plus, minus] = self.sign_pair(ctx);
        (plus + minus) / 2
    }

    fn sign_for(&mut self, ctx: &LevelContext<'_>, negative: bool) -> u32 {
        self.sign_pair(ctx)[usize::from(negative)]
    }

    fn eob_policy(&self) -> EobPolicy {
        self.eob_policy
    }

    fn parity_hiding(&self) -> bool {
        self.parity_hiding
    }
}
