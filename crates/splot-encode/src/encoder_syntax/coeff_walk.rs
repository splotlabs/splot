// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The writer and the rate models share this § 5.20.7.27 level pass.
//! The coefficient grid supplies the contexts. For a clean 2D grid the
//! high-frequency contexts can also be prepared together in raster order.

use fearless_simd::{i32x16, prelude::*, u8x32, u16x16};
use splot_core::coefficient::{LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
use splot_core::symbol::{Symbol, row_word};
use splot_core::write::WriteError;

use crate::rd::{symbol_cost, symbol_cost_n, symbol_cost_row4};
use crate::symbol_encoder::{
    FastCoeffSession, SymbolSink, adapt_cdf_u16, adapt_cdf_u16_arity, adapt_row4,
};

use super::{
    CoeffLevels, EncoderSyntaxError, IntraTileSyntax, LEVEL_STRIDE, MAX_QUANT_MAGNITUDE,
    TransformBlock, level_sum, rule, tcq_next_state, tcq_quantizer, tx_class_index,
    txb_skip_tx_size_ctx, visible_max_level,
};

trait WalkSymbol<E> {
    const NEEDS_JOURNAL: bool = true;
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E>;
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E>;
}

struct FnWalk<F>(F);

impl<E, F: FnMut(&mut [u16], usize) -> Result<(), E>> WalkSymbol<E> for FnWalk<F> {
    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        (self.0)(cdf, value)
    }

    #[inline]
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        (self.0)(cdf, value)
    }
}

struct SinkWalk<'a, S>(&'a mut S);

impl<E, S> WalkSymbol<E> for SinkWalk<'_, S>
where
    E: From<EncoderSyntaxError> + From<WriteError>,
    S: SymbolSink,
{
    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        self.0.symbol_coeff_n::<N>(cdf, Symbol::new(value))?;
        Ok(())
    }

    #[inline]
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        self.0.symbol(cdf, Symbol::new(value))?;
        Ok(())
    }
}

struct FastWalk<'a>(FastCoeffSession<'a>);

impl<E> WalkSymbol<E> for FastWalk<'_>
where
    E: From<EncoderSyntaxError> + From<WriteError>,
{
    #[expect(
        clippy::inline_always,
        reason = "hot path of fixed-arity coefficient walk"
    )]
    #[inline(always)]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        self.0.emit_n::<N>(cdf, value)?;
        Ok(())
    }

    #[inline]
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        self.0.emit_dyn(cdf, value)?;
        Ok(())
    }
}

struct RateWalk<'a, const ADAPT: bool>(&'a mut u64);

impl<E, const ADAPT: bool> WalkSymbol<E> for RateWalk<'_, ADAPT>
where
    E: From<EncoderSyntaxError> + From<WriteError>,
{
    const NEEDS_JOURNAL: bool = ADAPT;

    #[expect(clippy::inline_always, reason = "hot path of fixed-arity rate walk")]
    #[inline(always)]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        if N == 4 {
            let row = row_word(cdf);
            *self.0 += symbol_cost_row4(row, value).0;
            if ADAPT {
                adapt_row4(cdf, row, value as u8)?;
            }
            return Ok(());
        }
        *self.0 += symbol_cost_n::<N>(cdf, value).0;
        if ADAPT {
            adapt_cdf_u16_arity::<N>(cdf, Symbol::new(value as u8))?;
        }
        Ok(())
    }

    #[inline]
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        *self.0 += symbol_cost(cdf, value).0;
        if ADAPT {
            adapt_cdf_u16(cdf, Symbol::new(value as u8))?;
        }
        Ok(())
    }
}

impl IntraTileSyntax {
    /// Sends the level-pass symbols of `tx` coded as the row-major adjusted
    /// `levels` with `eob >= 1` (`width` adjusted samples per row) to
    /// `symbol`, from scan index `eob - 1` down to 0: each `coeff_base_eob`
    /// or `coeff_base` row and value, then the `coeff_br` row and value when
    /// coded. Each level, and its TCQ state, is stored in `grid` as it is
    /// coded, as the decoder's level pass does.
    ///
    /// # Errors
    /// Returns the errors of `symbol`, [`EncoderSyntaxError::Unsupported`] for
    /// a `width` that is not a power of two or does not divide the length of
    /// `levels`, an `eob` past the scan, a zero level at `eob - 1` or a level
    /// of `MAX_QUANT_MAGNITUDE` or more, and [`EncoderSyntaxError::Rule`] for a
    /// CDF table defect or a position outside `grid`.
    #[inline]
    pub fn code_coeff_levels<E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, eob): (&[i32], usize, usize),
        symbol: impl FnMut(&mut [u16], usize) -> Result<(), E>,
    ) -> Result<(), E> {
        match self.code_coeff_levels_with::<false, E>(
            tx,
            grid,
            (levels, width, eob),
            FnWalk(symbol),
        )? {
            None => Ok(()),
            Some(_) => Err(EncoderSyntaxError::Unsupported("coefficient level").into()),
        }
    }

    /// Sends `tx`'s level-pass symbols directly to `symbols`, checking
    /// `|level| < MAX_QUANT_MAGNITUDE` while walking `scan[..eob]` and
    /// returning `Ok(Some(level))` when out of range.
    #[inline]
    pub(crate) fn code_coeff_levels_sink_bounded<E: From<EncoderSyntaxError> + From<WriteError>>(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, eob): (&[i32], usize, usize),
        symbols: &mut impl SymbolSink,
    ) -> Result<Option<i32>, E> {
        if let Some(session) = symbols.try_fast_coeff_session() {
            return self.code_coeff_levels_with::<true, E>(
                tx,
                grid,
                (levels, width, eob),
                FastWalk(session),
            );
        }
        if let Some((bits, adapt)) = symbols.try_rate_bits() {
            return if adapt {
                self.code_coeff_levels_with::<true, E>(
                    tx,
                    grid,
                    (levels, width, eob),
                    RateWalk::<true>(bits),
                )
            } else {
                self.code_coeff_levels_with::<true, E>(
                    tx,
                    grid,
                    (levels, width, eob),
                    RateWalk::<false>(bits),
                )
            };
        }
        self.code_coeff_levels_with::<true, E>(tx, grid, (levels, width, eob), SinkWalk(symbols))
    }

    #[inline]
    fn code_coeff_levels_with<const SKIP_FAR_GRID: bool, E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, eob): (&[i32], usize, usize),
        mut walk: impl WalkSymbol<E>,
    ) -> Result<Option<i32>, E> {
        let (plane, tx_size) = (tx.plane, tx.tx_size);
        if !width.is_power_of_two() || levels.len() % width != 0 {
            return Err(EncoderSyntaxError::Unsupported("level row width").into());
        }
        let log2_w = width.trailing_zeros();
        let height = levels.len() / width;
        let scan = grid.scan();
        let scan = scan.get(..eob).ok_or(EncoderSyntaxError::Unsupported(
            "end of block past the scan",
        ))?;
        let tx_size_ctx = txb_skip_tx_size_ctx(tx_size);
        let tx_class = tx_class_index(grid.class);
        let has_tcq = grid.tcq_state().is_some();
        if tx_class == 0 && !grid.hidden && (width, height) == grid.extent() {
            return self.code_coeff_levels_2d::<SKIP_FAR_GRID, E>(
                tx,
                grid,
                (levels, width, scan),
                walk,
            );
        }
        grid.nonzero.0 = 0;
        for (c, &pos) in scan.iter().enumerate().rev() {
            let pos = usize::from(pos);
            let (row, col) = (pos >> log2_w, pos & (width - 1));
            let is_lf = grid.is_low_frequency(row, col, plane);
            let shift = u32::from(grid.hides(c));
            let raw = levels.get(pos).copied().unwrap_or(0);
            let magnitude = raw.unsigned_abs();
            if magnitude >= MAX_QUANT_MAGNITUDE {
                return Ok(Some(raw));
            }
            let (level, _) = grid.split(c, magnitude >> shift, is_lf, plane);
            if c > 0 {
                grid.nonzero.push(pos as u16, level);
            }
            let base_levels = if is_lf {
                LF_NUM_BASE_LEVELS
            } else {
                NUM_BASE_LEVELS
            };
            let base = level.min(base_levels + 1);
            if c == eob - 1 {
                let row = self.coeff_base_eob_cdf(plane, tx_size, c, (log2_w, height), is_lf)?;
                let value =
                    (base as usize)
                        .checked_sub(1)
                        .ok_or(EncoderSyntaxError::Unsupported(
                            "zero level at the end of block",
                        ))?;
                walk.emit_dyn(row, value)?;
            } else {
                let quantizer = if has_tcq {
                    grid.tcq_state().map_or(0, tcq_quantizer)
                } else {
                    0
                };
                let row = self.coeff_base_cdf_walk(
                    grid,
                    (plane, tx_size_ctx, tx_class, quantizer),
                    (row, col, c),
                    is_lf,
                )?;
                walk.emit_dyn(row, base as usize)?;
            }
            if base > base_levels && !(is_lf && plane > 0) {
                let row = self.coeff_br_cdf(grid, plane, (row, col), is_lf)?;
                walk.emit_dyn(row, (level - base) as usize)?;
            }
            grid.set(row, col, level)?;
            if let Some(state) = grid.tcq_state() {
                grid.set_tcq_state(tcq_next_state(state, level));
            }
        }
        Ok(None)
    }

    /// [`Self::code_coeff_levels_with`] of a block of class 2D that hides no
    /// parity: its scan starts with the low-frequency positions.
    #[inline]
    fn code_coeff_levels_2d<const SKIP_FAR_GRID: bool, E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, scan): (&[i32], usize, &[u16]),
        mut walk: impl WalkSymbol<E>,
    ) -> Result<Option<i32>, E> {
        let Some((&last, rest)) = scan.split_last() else {
            return Ok(None);
        };
        let (luma, log2_w) = (tx.plane == 0, width.trailing_zeros());
        let (lf, hf) = rest.split_at(rest.len().min(if luma { LUMA_LF_LEN } else { 1 }));
        let is_lf = hf.is_empty() && rest.len() < if luma { LUMA_LF_LEN } else { 1 };

        let raw = levels.get(usize::from(last)).copied().unwrap_or(0);
        if raw.unsigned_abs() >= MAX_QUANT_MAGNITUDE {
            return Ok(Some(raw));
        }
        let (row, col) = (usize::from(last) >> log2_w, usize::from(last) & (width - 1));
        let (level, _) = grid.split(rest.len(), raw.unsigned_abs(), is_lf, tx.plane);
        let base_levels = if is_lf {
            LF_NUM_BASE_LEVELS
        } else {
            NUM_BASE_LEVELS
        };
        let base = level.min(base_levels + 1);
        let value = base.checked_sub(1).ok_or(EncoderSyntaxError::Unsupported(
            "zero level at the end of block",
        ))?;
        let shape = (log2_w, levels.len() / width);
        let cdf = self.coeff_base_eob_cdf(tx.plane, tx.tx_size, rest.len(), shape, is_lf)?;
        walk.emit_dyn(cdf, value as usize)?;
        if base > base_levels && (luma || !is_lf) {
            let cdf = self.coeff_br_cdf(grid, tx.plane, (row, col), is_lf)?;
            walk.emit::<4>(cdf, (level - base) as usize)?;
        }
        grid.nonzero.0 = 0;
        if !rest.is_empty() {
            grid.nonzero.push(last, level);
        }
        let mut packed;
        let contexts = if hf.len() >= 16 && grid.dirty_len == 0 {
            packed = [0; SCRATCH];
            let diag = row + col;
            let n = ((diag + 1) * width).min(levels.len()).next_multiple_of(16);
            let ranks = crate::kernels::rdoq::ranks_2d(width, levels.len() / width);
            crate::kernels::encode_simd!(Some(self.backend), simd =>
                high_contexts(simd, tx.plane, log2_w, &levels[..n], &ranks[..n], scan.len(), &mut packed)
            );
            Some(&packed)
        } else {
            None
        };
        if !SKIP_FAR_GRID || contexts.is_none() || row + col <= 5 {
            grid.set_in_bounds(row, col, level);
        }
        grid.touch_rows(if SKIP_FAR_GRID && contexts.is_some() {
            (row + col).min(5)
        } else {
            row + col
        });
        let tcq = grid.tcq_state();
        let mut pass = LevelPass {
            contexts,
            syntax: self,
            levels,
            log2_w,
            plane: tx.plane,
            tx_size_ctx: txb_skip_tx_size_ctx(tx.tx_size),
            tcq: u32::from(tcq.is_some()),
            state: tcq.map_or(0, |state| tcq_next_state(state, level)),
        };
        let bad = if luma {
            match pass.code_hf::<true, SKIP_FAR_GRID, E, _>(grid, hf, &mut walk)? {
                None => pass.code::<true, true, 6, E, _>(grid, lf, &mut walk)?,
                bad => bad,
            }
        } else {
            match pass.code_hf::<false, SKIP_FAR_GRID, E, _>(grid, hf, &mut walk)? {
                None => pass.code::<false, true, 6, E, _>(grid, lf, &mut walk)?,
                bad => bad,
            }
        };
        if let Some(state) = &mut grid.tcq {
            *state = pass.state;
        }
        if !rest.is_empty() && levels.first().is_some_and(|&dc| dc != 0) {
            grid.nonzero.0 -= 1;
        }
        Ok(bad)
    }
}

/// The low-frequency positions of a luma block of class 2D: the four first
/// diagonals (`get_lf_limits`, § 5.20.7.27).
const LUMA_LF_LEN: usize = 10;

/// The `coeff_base` and `coeff_br` symbols before the last coefficient of a
/// block of class 2D.
struct LevelPass<'a> {
    contexts: Option<&'a [u8; SCRATCH]>,
    syntax: &'a mut IntraTileSyntax,
    levels: &'a [i32],
    log2_w: u32,
    plane: usize,
    tx_size_ctx: usize,
    /// 1 for TCQ levels.
    tcq: u32,
    /// `tcqState`; 0 without TCQ.
    state: usize,
}

impl LevelPass<'_> {
    #[inline]
    fn code_hf<
        const LUMA: bool,
        const SKIP_FAR_GRID: bool,
        E: From<EncoderSyntaxError>,
        W: WalkSymbol<E>,
    >(
        &mut self,
        grid: &mut CoeffLevels,
        scan: &[u16],
        walk: &mut W,
    ) -> Result<Option<i32>, E> {
        let Some(contexts) = self.contexts else {
            return self.code::<LUMA, false, 4, E, W>(grid, scan, walk);
        };
        let width_mask = (1 << self.log2_w) - 1;
        let threshold = visible_max_level(false, self.plane) - self.tcq;
        let (cdfs, journal) = (&mut self.syntax.cdfs, &mut self.syntax.journal);
        let base_addr = cdfs.rows_span().0;
        let mut rows = cdfs
            .coeff_rows_mut()
            .level_rows(self.tx_size_ctx)
            .map_err(rule("coeff_base row"))?;
        let levels = self.levels;
        let len_mask = levels.len().saturating_sub(1);
        let pow2_len = levels.len().is_power_of_two();
        for &pos_u16 in scan.iter().rev() {
            let pos = usize::from(pos_u16);
            let raw = if pow2_len && pos < levels.len() {
                levels[pos & len_mask]
            } else {
                levels.get(pos).copied().unwrap_or(0)
            };
            let magnitude = raw.unsigned_abs();
            if magnitude >= MAX_QUANT_MAGNITUDE {
                return Ok(Some(raw));
            }
            let level = if magnitude < threshold {
                magnitude
            } else {
                threshold + ((magnitude - threshold) & self.tcq)
            };
            let base = level.min(3);
            let pair = contexts[pos.min(SCRATCH - 1)];
            let cdf = if LUMA {
                rows.base_hf_row(usize::from(pair & 15), tcq_quantizer(self.state))
            } else {
                rows.base_uv_row(usize::from(pair & 15))
            };
            if W::NEEDS_JOURNAL {
                journal.log_n(base_addr, cdf);
            }
            walk.emit::<4>(cdf, base as usize)?;
            if base > 2 {
                let br_cdf = rows.br_row_fast(LUMA, false, usize::from(pair >> 4));
                if W::NEEDS_JOURNAL {
                    journal.log_n(base_addr, br_cdf);
                }
                walk.emit::<4>(br_cdf, (level - base) as usize)?;
            }
            let (row, col) = (pos >> self.log2_w, pos & width_mask);
            if !SKIP_FAR_GRID || row + col <= 5 {
                grid.set_in_bounds(row, col, level);
            }
            grid.nonzero.push(pos_u16, level);
            if self.tcq != 0 {
                self.state = tcq_next_state(self.state, level);
            }
        }
        Ok(None)
    }

    /// Codes the coefficients of `scan` from the last to the first; `N` is the
    /// number of `coeff_base` symbols of the region.
    ///
    /// No branch depends on whether a level is zero: a wrong guess costs more
    /// than the symbol.
    #[inline]
    fn code<
        const LUMA: bool,
        const LF: bool,
        const N: usize,
        E: From<EncoderSyntaxError>,
        W: WalkSymbol<E>,
    >(
        &mut self,
        grid: &mut CoeffLevels,
        scan: &[u16],
        walk: &mut W,
    ) -> Result<Option<i32>, E> {
        let width_mask = (1 << self.log2_w) - 1;
        let threshold = visible_max_level(LF, self.plane) - self.tcq;
        let base_levels = N as u32 - 2;
        let (cdfs, journal) = (&mut self.syntax.cdfs, &mut self.syntax.journal);
        let base_addr = cdfs.rows_span().0;
        let mut rows = cdfs
            .coeff_rows_mut()
            .level_rows(self.tx_size_ctx)
            .map_err(rule("coeff_base row"))?;
        let levels = self.levels;
        let len_mask = levels.len().saturating_sub(1);
        let pow2_len = levels.len().is_power_of_two();
        for &pos_u16 in scan.iter().rev() {
            let pos = usize::from(pos_u16);
            let (row, col) = (pos >> self.log2_w, pos & width_mask);
            let raw = if pow2_len && pos < levels.len() {
                levels[pos & len_mask]
            } else {
                levels.get(pos).copied().unwrap_or(0)
            };
            let magnitude = raw.unsigned_abs();
            if magnitude >= MAX_QUANT_MAGNITUDE {
                return Ok(Some(raw));
            }
            let level = if magnitude < threshold {
                magnitude
            } else {
                threshold + ((magnitude - threshold) & self.tcq)
            };
            let base = level.min(base_levels + 1);
            let base_ctx = if LUMA {
                let mag = level_sum(
                    grid.level(),
                    (row, col),
                    [1, 2, LEVEL_STRIDE, LEVEL_STRIDE + 1, LEVEL_STRIDE * 2],
                    LF,
                );
                let ctx = (mag + 1) >> 1;
                let diag = row + col;
                if LF {
                    let (cap, offset) = match diag {
                        0 => (8, 0),
                        1 => (6, 9),
                        _ => (4, 16),
                    };
                    ctx.min(cap) + offset
                } else {
                    ctx.min(4) + 5 * (usize::from(diag >= 6) + usize::from(diag >= 8))
                }
            } else {
                let mag = level_sum(
                    grid.level(),
                    (row, col),
                    [1, LEVEL_STRIDE, LEVEL_STRIDE + 1],
                    LF,
                );
                ((mag + 1) >> 1).min(3) + if self.plane == 1 { 0 } else { 4 }
            };
            if LF {
                let cdf = if LUMA {
                    rows.base_lf_row(base_ctx, tcq_quantizer(self.state))
                } else {
                    rows.base_lf_uv_row(base_ctx)
                };
                if W::NEEDS_JOURNAL {
                    journal.log_n(base_addr, cdf);
                }
                walk.emit::<N>(cdf, base as usize)?;
            } else {
                let cdf = if LUMA {
                    rows.base_hf_row(base_ctx, tcq_quantizer(self.state))
                } else {
                    rows.base_uv_row(base_ctx)
                };
                if W::NEEDS_JOURNAL {
                    journal.log_n(base_addr, cdf);
                }
                walk.emit::<N>(cdf, base as usize)?;
            }
            if base > base_levels && (LUMA || !LF) {
                let br_ctx = grid.br_context(self.plane, (row, col), LF);
                let cdf = rows.br_row_fast(LUMA, LF, br_ctx);
                if W::NEEDS_JOURNAL {
                    journal.log_n(base_addr, cdf);
                }
                walk.emit::<4>(cdf, (level - base) as usize)?;
            }
            grid.set_in_bounds(row, col, level);
            grid.nonzero.push(pos_u16, level);
            if self.tcq != 0 {
                self.state = tcq_next_state(self.state, level);
            }
        }
        Ok(None)
    }
}

/// Two zero rows follow the largest adjusted block.
const SCRATCH: usize = 32 * (32 + 2);

/// Pack the high-frequency base and BR contexts into the low and high
/// nibbles. Every neighbor is later in the 2D scan. The BR cap of five is
/// at most the smallest visible HF level cap, including TCQ.
#[expect(clippy::inline_always, reason = "use the caller's SIMD scope")]
#[inline(always)]
fn high_contexts<S: Simd>(
    simd: S,
    plane: usize,
    log2_w: u32,
    levels: &[i32],
    ranks: &[u16],
    end: usize,
    data: &mut [u8; SCRATCH],
) {
    let width = 1usize << log2_w;
    let input = levels.as_chunks::<16>().0;
    let positions = ranks.as_chunks::<16>().0;
    for ((x, r), out) in input
        .iter()
        .zip(positions)
        .zip(data.as_chunks_mut::<16>().0)
    {
        let (a, b) = i32x16::load_array_ref(simd, x).split();
        let mag = a.saturating_narrow(b).abs().cast_unsigned().min(5);
        let valid = u16x16::load_array_ref(simd, r)
            .cast_signed()
            .simd_lt(end as i16);
        let (lo, hi) = (mag.cast_signed() & valid.to_vector()).split();
        lo.saturating_narrow(hi).cast_unsigned().store_array(out);
    }
    let lane = u8x32::load_array_ref(
        simd,
        &[
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23,
            24, 25, 26, 27, 28, 29, 30, 31,
        ],
    );
    let col = lane & (width - 1) as u8;
    let right = col.simd_lt((width - 1) as u8).to_vector().cast_unsigned();
    let far = col.simd_lt((width - 2) as u8).to_vector().cast_unsigned();
    for start in (0..levels.len()).step_by(32) {
        let read = {
            #[inline(always)]
            |k: usize| u8x32::from_slice(simd, &data[start + k..][..32])
        };
        let x = read(1) & right;
        let y = read(width);
        let z = read(width + 1) & right;
        let near = x.min(3) + y.min(3) + z.min(3) + 1;
        let base = if plane == 0 {
            let sum = near + (read(2) & far).min(3) + read(2 * width).min(3);
            let diag = (lane >> log2_w) + ((start >> log2_w) as u8) + col;
            let band = -(diag.simd_ge(6).to_vector() + diag.simd_ge(8).to_vector());
            (sum >> 1).min(4) + band.cast_unsigned() * 5
        } else {
            (near >> 1).min(3) + if plane == 1 { 0 } else { 4 }
        };
        let br = ((x + y + z + 1) >> 1).min(if plane == 0 { 6 } else { 3 });
        (base | (br << 4)).store_slice(&mut data[start..][..32]);
    }
}
