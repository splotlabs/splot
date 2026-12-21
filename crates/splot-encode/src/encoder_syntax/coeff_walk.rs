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
    fn emit_zero<const N: usize>(&mut self, cdf: &mut [u16]) -> Result<(), E>;
    fn emit_dyn(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E>;
}

struct FnWalk<F>(F);

impl<E, F: FnMut(&mut [u16], usize) -> Result<(), E>> WalkSymbol<E> for FnWalk<F> {
    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        (self.0)(cdf, value)
    }

    #[expect(clippy::inline_always, reason = "hot path of coefficient walk")]
    #[inline(always)]
    fn emit_zero<const N: usize>(&mut self, cdf: &mut [u16]) -> Result<(), E> {
        (self.0)(cdf, 0)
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
    #[inline]
    fn emit<const N: usize>(&mut self, cdf: &mut [u16], value: usize) -> Result<(), E> {
        let value =
            u8::try_from(value).map_err(|_| EncoderSyntaxError::Unsupported("symbol value"))?;
        self.0.symbol_coeff_n::<N>(cdf, Symbol::new(value))?;
        Ok(())
    }

    #[inline]
    fn emit_zero<const N: usize>(&mut self, cdf: &mut [u16]) -> Result<(), E> {
        self.0.symbol_zero_n::<N>(cdf)?;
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

    #[expect(
        clippy::inline_always,
        reason = "hot path of fixed-arity zero coefficient walk"
    )]
    #[inline(always)]
    fn emit_zero<const N: usize>(&mut self, cdf: &mut [u16]) -> Result<(), E> {
        self.0.emit_zero_n::<N>(cdf)?;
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
    /// `levels`, an `eob` past the scan or a zero level at `eob - 1`, and [`EncoderSyntaxError::Rule`] for a CDF table
    /// defect or a position outside `grid`.
    #[inline]
    pub fn code_coeff_levels<E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, eob): (&[i32], usize, usize),
        symbol: impl FnMut(&mut [u16], usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let _ = self.code_coeff_levels_with::<E, false, false>(
            tx,
            grid,
            (levels, width, eob),
            FnWalk(symbol),
        )?;
        Ok(())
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
        if !self.is_recording_journal()
            && grid.tcq_state().is_none()
            && !grid.hidden
            && let Some(session) = symbols.try_fast_coeff_session()
        {
            return self.code_coeff_levels_with::<E, true, true>(
                tx,
                grid,
                (levels, width, eob),
                FastWalk(session),
            );
        }
        self.code_coeff_levels_with::<E, true, true>(
            tx,
            grid,
            (levels, width, eob),
            SinkWalk(symbols),
        )
    }

    #[inline]
    fn code_coeff_levels_with<
        E: From<EncoderSyntaxError>,
        const CHECK_OOB: bool,
        const RECORD_NZ: bool,
    >(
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
        if !has_tcq && !grid.hidden && !levels.is_empty() && (width, height) == grid.extent() {
            return if !self.is_recording_journal() {
                self.code_coeff_levels_fast::<E, true, CHECK_OOB, RECORD_NZ>(
                    tx,
                    grid,
                    (levels, width, scan),
                    tx_size_ctx,
                    tx_class,
                    walk,
                )
            } else {
                self.code_coeff_levels_fast::<E, false, CHECK_OOB, false>(
                    tx,
                    grid,
                    (levels, width, scan),
                    tx_size_ctx,
                    tx_class,
                    walk,
                )
            };
        }
        for (c, &pos) in scan.iter().enumerate().rev() {
            let pos = usize::from(pos);
            let (row, col) = (pos >> log2_w, pos & (width - 1));
            let is_lf = grid.is_low_frequency(row, col, plane);
            let shift = u32::from(grid.hides(c));
            let raw = levels.get(pos).copied().unwrap_or(0);
            let magnitude = raw.unsigned_abs();
            if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                return Ok(Some(raw));
            }
            let (level, _) = grid.split(c, magnitude >> shift, is_lf, plane);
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

    #[inline]
    fn code_coeff_levels_fast<
        E: From<EncoderSyntaxError>,
        const UNRECORDED: bool,
        const CHECK_OOB: bool,
        const RECORD_NZ: bool,
    >(
        &mut self,
        tx: &TransformBlock,
        grid: &mut CoeffLevels,
        (levels, width, scan): (&[i32], usize, &[u16]),
        tx_size_ctx: usize,
        tx_class: usize,
        mut walk: impl WalkSymbol<E>,
    ) -> Result<Option<i32>, E> {
        let Some((&last_pos, rest_scan)) = scan.split_last() else {
            return Ok(None);
        };
        let (plane, tx_size) = (tx.plane, tx.tx_size);
        let log2_w = width.trailing_zeros();
        let height = levels.len() / width;
        let level_mask = width * height - 1;
        let exact_len = levels.len() == width * height && (width * height).is_power_of_two();
        let width_mask = width - 1;
        let max_lf = visible_max_level(true, plane);
        let max_hf = visible_max_level(false, plane);
        let is_2d = tx_class == 0;
        let lf_for = |grid: &CoeffLevels, pos: usize, row: usize, col: usize| -> bool {
            if is_2d {
                if plane > 0 { pos == 0 } else { row + col < 4 }
            } else {
                grid.is_low_frequency(row, col, plane)
            }
        };
        let mut grid_clear_done = false;
        {
            let pos = usize::from(last_pos);
            let (row, col) = (pos >> log2_w, pos & width_mask);
            let is_lf = lf_for(grid, pos, row, col);
            let raw = if exact_len {
                levels[pos & level_mask]
            } else {
                levels.get(pos).copied().unwrap_or(0)
            };
            let magnitude = raw.unsigned_abs();
            if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                return Ok(Some(raw));
            }
            if UNRECORDED && RECORD_NZ {
                grid.clear_nz();
                grid_clear_done = true;
                if !rest_scan.is_empty() {
                    grid.push_nz(last_pos);
                }
            }
            let level = magnitude.min(if is_lf { max_lf } else { max_hf });
            let base_levels = if is_lf {
                LF_NUM_BASE_LEVELS
            } else {
                NUM_BASE_LEVELS
            };
            let base = level.min(base_levels + 1);
            let value = (base as usize)
                .checked_sub(1)
                .ok_or(EncoderSyntaxError::Unsupported(
                    "zero level at the end of block",
                ))?;
            let cdf_row =
                self.coeff_base_eob_cdf(plane, tx_size, rest_scan.len(), (log2_w, height), is_lf)?;
            if is_lf && plane == 0 {
                walk.emit::<5>(cdf_row, value)?;
            } else if is_lf {
                walk.emit_dyn(cdf_row, value)?;
            } else {
                walk.emit::<3>(cdf_row, value)?;
            }
            if base > base_levels && !(is_lf && plane > 0) {
                let cdf_row = self.coeff_br_cdf(grid, plane, (row, col), is_lf)?;
                walk.emit::<4>(cdf_row, (level - base) as usize)?;
            }
            grid.set_in_bounds(row, col, level);
        }
        for (c, &pos) in rest_scan.iter().enumerate().rev() {
            let pos = usize::from(pos);
            let (row, col) = (pos >> log2_w, pos & width_mask);
            let is_lf = lf_for(grid, pos, row, col);
            let raw = if exact_len {
                levels[pos & level_mask]
            } else {
                levels.get(pos).copied().unwrap_or(0)
            };
            let magnitude = raw.unsigned_abs();
            let cdf_row = if UNRECORDED && is_2d {
                if plane == 0 {
                    if !is_lf {
                        let cdf =
                            self.coeff_base_2d_luma_hf_row(grid.level(), tx_size_ctx, row, col)?;
                        if magnitude == 0 {
                            walk.emit_zero::<4>(cdf)?;
                            continue;
                        }
                        if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                            return Ok(Some(raw));
                        }
                        cdf
                    } else {
                        if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                            return Ok(Some(raw));
                        }
                        self.coeff_base_2d_luma_row(grid.level(), tx_size_ctx, (row, col, c), true)?
                    }
                } else {
                    if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                        return Ok(Some(raw));
                    }
                    self.coeff_base_2d_chroma_row(grid.level(), (plane, row, col), is_lf)?
                }
            } else if UNRECORDED {
                if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                    return Ok(Some(raw));
                }
                self.coeff_base_cdf_walk_unrecorded(
                    grid,
                    (plane, tx_size_ctx, tx_class),
                    (row, col, c),
                    is_lf,
                )?
            } else {
                if CHECK_OOB && magnitude >= MAX_QUANT_MAGNITUDE {
                    return Ok(Some(raw));
                }
                self.coeff_base_cdf_walk_with_hidden(
                    grid,
                    (plane, tx_size_ctx, tx_class, 0),
                    (row, col, c),
                    is_lf,
                    false,
                )?
            };
            if magnitude == 0 {
                if is_lf {
                    walk.emit_zero::<6>(cdf_row)?;
                } else {
                    walk.emit_zero::<4>(cdf_row)?;
                }
                continue;
            }
            if grid_clear_done && c > 0 {
                grid.push_nz(pos as u16);
            }
            let level = magnitude.min(if is_lf { max_lf } else { max_hf });
            let base_levels = if is_lf {
                LF_NUM_BASE_LEVELS
            } else {
                NUM_BASE_LEVELS
            };
            let base = level.min(base_levels + 1);
            if is_lf {
                walk.emit::<6>(cdf_row, base as usize)?;
            } else {
                walk.emit::<4>(cdf_row, base as usize)?;
            }
            if base > base_levels && !(is_lf && plane > 0) {
                let cdf_row = self.coeff_br_cdf(grid, plane, (row, col), is_lf)?;
                walk.emit::<4>(cdf_row, (level - base) as usize)?;
            }
            grid.set_in_bounds(row, col, level);
        }
        Ok(None)
    }
}
