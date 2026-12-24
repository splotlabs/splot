// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The § 5.20.7.27 level pass of a transform block in one call: the contexts
//! of every scan position come from the decoder's own context functions,
//! inside the decoder crate, so the writer and the rate models share one walk.

use splot_core::coefficient::{LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
use splot_core::symbol::Symbol;
use splot_core::write::WriteError;

use crate::symbol_encoder::{FastCoeffSession, SymbolSink};

use super::{
    CoeffLevels, EncoderSyntaxError, IntraTileSyntax, MAX_QUANT_MAGNITUDE, TransformBlock,
    tcq_next_state, tcq_quantizer, tx_class_index, txb_skip_tx_size_ctx, visible_max_level,
};

trait WalkSymbol<E> {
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
        match self.code_coeff_levels_with::<E>(tx, grid, (levels, width, eob), FnWalk(symbol))? {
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
            return self.code_coeff_levels_with::<E>(
                tx,
                grid,
                (levels, width, eob),
                FastWalk(session),
            );
        }
        self.code_coeff_levels_with::<E>(tx, grid, (levels, width, eob), SinkWalk(symbols))
    }

    #[inline]
    fn code_coeff_levels_with<E: From<EncoderSyntaxError>>(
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
            return self.code_coeff_levels_2d(tx, grid, (levels, width, scan), walk);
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
    fn code_coeff_levels_2d<E: From<EncoderSyntaxError>>(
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
        grid.set_in_bounds(row, col, level);
        grid.touch_rows(row + col);
        let tcq = grid.tcq_state();
        let mut pass = LevelPass {
            syntax: self,
            levels,
            log2_w,
            plane: tx.plane,
            tx_size_ctx: txb_skip_tx_size_ctx(tx.tx_size),
            tcq: u32::from(tcq.is_some()),
            state: tcq.map_or(0, |state| tcq_next_state(state, level)),
        };
        let bad = if luma {
            match pass.code::<true, false, 4, E>(grid, hf, &mut walk)? {
                None => pass.code::<true, true, 6, E>(grid, lf, &mut walk)?,
                bad => bad,
            }
        } else {
            match pass.code::<false, false, 4, E>(grid, hf, &mut walk)? {
                None => pass.code::<false, true, 6, E>(grid, lf, &mut walk)?,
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
    /// Codes the coefficients of `scan` from the last to the first; `N` is the
    /// number of `coeff_base` symbols of the region.
    ///
    /// No branch depends on whether a level is zero: a wrong guess costs more
    /// than the symbol.
    #[inline]
    fn code<const LUMA: bool, const LF: bool, const N: usize, E: From<EncoderSyntaxError>>(
        &mut self,
        grid: &mut CoeffLevels,
        scan: &[u16],
        walk: &mut impl WalkSymbol<E>,
    ) -> Result<Option<i32>, E> {
        let width_mask = (1 << self.log2_w) - 1;
        let threshold = visible_max_level(LF, self.plane) - self.tcq;
        let base_levels = N as u32 - 2;
        for &pos in scan.iter().rev() {
            let pos = usize::from(pos);
            let (row, col) = (pos >> self.log2_w, pos & width_mask);
            let raw = self.levels.get(pos).copied().unwrap_or(0);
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
            let cdf = if LUMA {
                let table = (self.tx_size_ctx, tcq_quantizer(self.state));
                self.syntax
                    .coeff_base_2d_luma_row(grid.level(), table, (row, col), LF)?
            } else {
                self.syntax
                    .coeff_base_2d_chroma_row(grid.level(), self.plane, (row, col), LF)?
            };
            walk.emit::<N>(cdf, base as usize)?;
            if base > base_levels && (LUMA || !LF) {
                let cdf = self.syntax.coeff_br_cdf(grid, self.plane, (row, col), LF)?;
                walk.emit::<4>(cdf, (level - base) as usize)?;
            }
            grid.set_in_bounds(row, col, level);
            grid.nonzero.push(pos as u16, level);
            if self.tcq != 0 {
                self.state = tcq_next_state(self.state, level);
            }
        }
        Ok(None)
    }
}
