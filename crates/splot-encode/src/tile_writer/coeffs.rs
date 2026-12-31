// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 5.20.7.27 `coeffs()` writer for transform blocks of every class without
//! forward skip coding, including TCQ, parity hiding, and the § 5.20.8.2 luma
//! transform type.

use crate::encoder_syntax::{
    CoeffLevels, FSC_MAX_LEVEL, IntraTileSyntax, MAX_GOLOMB_PREFIX_BITS, MAX_QUANT_MAGNITUDE,
    ParityHiding, TransformBlock, coefficient_scan, tx_log2, type_scan,
};
use crate::kernels::rdoq::scan_end;
use crate::symbol_encoder::SymbolSink;
use splot_core::coefficient::NUM_BASE_LEVELS;
use splot_core::simd::SimdBackend;
use splot_core::symbol::Symbol;

use super::{Result, TileWriterError};

/// The `eob_pt_256`/`512`/`1024` symbol that carries an `eob_pt_*_extra` literal.
const LAST_PLAIN_EOB_PT_SYMBOL: usize = 7;

/// The `Adjusted_Tx_Size` `(log2 width, log2 height)`: each side capped at 32.
pub(crate) fn adjusted_log2(tx_size: usize) -> Result<(u32, u32)> {
    Ok(tx_log2(tx_size).map(|(w, h)| (w.min(5), h.min(5)))?)
}

pub(super) fn write_coeffs_with_eob_in(
    syntax: &mut IntraTileSyntax,
    symbols: &mut impl SymbolSink,
    tx: &TransformBlock,
    levels: &[i32],
    eob_u_nonzero: bool,
    known_eob: Option<usize>,
    grid_cache: Option<&mut Option<CoeffLevels>>,
) -> Result<usize> {
    let coded = code_coeffs(
        syntax,
        symbols,
        tx,
        levels,
        eob_u_nonzero,
        known_eob,
        grid_cache,
    )?;
    syntax.record_coefficients(tx, coded.cul_level, coded.dc_category)?;
    Ok(coded.eob)
}

/// What the § 5.20.7.27 walk leaves for the neighbour contexts.
#[derive(Default)]
pub(crate) struct CodedCoeffs {
    pub(crate) eob: usize,
    cul_level: u8,
    dc_category: u8,
}

/// The `eob` of the row-major adjusted `levels` in the scan of `tx.tx_type`.
pub(crate) fn eob(backend: SimdBackend, tx: &TransformBlock, levels: &[i32]) -> Result<usize> {
    Ok(crate::encoder_syntax::block_eob(backend, tx, levels)?)
}

/// `known`, or the [`eob`] of `levels`.
pub(crate) fn known_eob(
    backend: SimdBackend,
    tx: &TransformBlock,
    levels: &[i32],
    known: Option<usize>,
) -> Result<usize> {
    debug_assert!(known.is_none_or(|known| eob(backend, tx, levels).is_ok_and(|eob| eob == known)));
    known.map_or_else(|| eob(backend, tx, levels), Ok)
}

/// The number of positions that the FSC syntax of `tx` codes for `levels`: those from the
/// first nonzero one in scan order.
pub(crate) fn coded_fsc_levels(tx: &TransformBlock, levels: &[i32]) -> Result<usize> {
    let scan = coefficient_scan(tx)?;
    let zeros = scan
        .iter()
        .take_while(|&&pos| levels[usize::from(pos)] == 0);
    Ok(scan.len() - zeros.count())
}

/// Sends the coefficient syntax of `tx` with row-major adjusted `levels`, coded
/// with `tx.tx_type`, to `sink`, without recording contexts.
#[inline]
pub(crate) fn code_coeffs(
    syntax: &mut IntraTileSyntax,
    symbols: &mut impl SymbolSink,
    tx: &TransformBlock,
    levels: &[i32],
    eob_u_nonzero: bool,
    known_eob: Option<usize>,
    mut grid_cache: Option<&mut Option<CoeffLevels>>,
) -> Result<CodedCoeffs> {
    let (log2_w, log2_h) = adjusted_log2(tx.tx_size)?;
    let (width, height) = (1usize << log2_w, 1usize << log2_h);
    if !levels.is_empty() && levels.len() != width * height {
        return Err(TileWriterError::LevelCount {
            expected: width * height,
            actual: levels.len(),
        });
    }
    if levels.is_empty() {
        write_symbol_n::<2>(symbols, syntax.txb_skip_cdf(tx, eob_u_nonzero)?, 1)?;
        return Ok(CodedCoeffs::default());
    }
    if syntax.uses_fsc(tx) {
        if let Some(&bad) = levels
            .iter()
            .find(|q| q.unsigned_abs() >= MAX_QUANT_MAGNITUDE)
        {
            return Err(TileWriterError::LevelOutOfRange(bad));
        }
        return code_fsc_coeffs(syntax, symbols, tx, levels, eob_u_nonzero);
    }
    let scan = type_scan(width, height, tx.tx_type)?;
    let eob = match known_eob {
        Some(end) => end,
        None => scan_end(
            syntax.samples.backend(),
            (width, height),
            tx.tx_type,
            scan,
            levels,
        )?,
    };
    let mut hidden = false;
    if eob > ParityHiding::MIN_AC as usize
        && let Some(parity) = syntax.parity_hiding(tx)
        && let Some(sum_abs1) = parity.sum_abs1(levels)?
    {
        if levels[usize::from(scan[0])].unsigned_abs() & 1 != sum_abs1 {
            return Err(TileWriterError::Unsupported(
                "a scan index 0 level of the wrong hidden parity",
            ));
        }
        hidden = true;
    }
    write_symbol_n::<2>(
        symbols,
        syntax.txb_skip_cdf(tx, eob_u_nonzero)?,
        usize::from(eob == 0),
    )?;
    if eob == 0 {
        return Ok(CodedCoeffs::default());
    }
    write_eob(syntax, symbols, tx, eob)?;
    if tx.plane == 0 {
        syntax.code_luma_tx_type(tx, eob, |cdf, value| write_symbol(symbols, cdf, value))?;
    } else if tx.plane == 1 {
        syntax.code_cctx_type(tx, eob, |cdf, value| write_symbol(symbols, cdf, value))?;
    }

    let plane = tx.plane;
    let tcq = syntax.uses_tcq(tx);
    if eob == 1
        && !hidden
        && scan[0] == 0
        && splot_recon::tx_class(tx.tx_type as usize) == splot_recon::TransformClass::TwoD
    {
        let raw = levels[0];
        let quant = raw.unsigned_abs();
        if quant >= MAX_QUANT_MAGNITUDE {
            return Err(TileWriterError::LevelOutOfRange(raw));
        }
        let tcq_shift = u32::from(tcq);
        let max_level = crate::encoder_syntax::visible_max_level(true, plane) - tcq_shift;
        let level = if quant < max_level {
            quant
        } else {
            max_level + ((quant - max_level) & tcq_shift)
        };
        let base_levels = splot_core::coefficient::LF_NUM_BASE_LEVELS;
        let base = level.min(base_levels + 1);
        let base_cdf = syntax.coeff_base_eob_cdf(plane, tx.tx_size, 0, (log2_w, height), true)?;
        write_symbol_n::<5>(symbols, base_cdf, (base - 1) as usize)?;
        if base > base_levels && plane == 0 {
            let br_cdf = syntax.coeff_br_cdf_origin(plane)?;
            write_symbol_n::<4>(symbols, br_cdf, (level - base) as usize)?;
        }
        let negative = u8::from(raw < 0);
        match syntax.sign_cdf_origin(tx)? {
            Some(cdf) => write_symbol_n::<2>(symbols, cdf, usize::from(negative))?,
            None => symbols.literal_bit(u32::from(negative))?,
        }
        if quant >= max_level {
            write_golomb(symbols, (quant - max_level) >> tcq_shift, 0)?;
        }
        return Ok(CodedCoeffs {
            eob: 1,
            cul_level: quant.min(4) as u8,
            dc_category: if raw < 0 { 1 } else { 2 },
        });
    }

    let mut grid = match grid_cache.as_deref_mut() {
        Some(slot) => CoeffLevels::take_cached(slot, tx)?,
        None => CoeffLevels::for_block(tx)?,
    };
    grid.set_hidden(hidden);
    if tcq {
        grid.set_tcq_state(0);
    }
    if let Some(bad) = syntax.code_coeff_levels_sink_bounded::<TileWriterError>(
        tx,
        &mut grid,
        (levels, width, eob),
        symbols,
    )? {
        return Err(TileWriterError::LevelOutOfRange(bad));
    }

    let mut cul_level = 0u32;
    let mut dc_category = 0u8;
    let mut hr_level_avg = 0u32;
    if !hidden {
        let tcq_shift = u32::from(tcq);
        let is_2d = grid.tx_class() == splot_recon::TransformClass::TwoD;
        let width_mask = width - 1;
        let max_lf = crate::encoder_syntax::visible_max_level(true, plane) - tcq_shift;
        let max_hf = crate::encoder_syntax::visible_max_level(false, plane) - tcq_shift;
        let min_max_level = max_lf.min(max_hf);
        let check_dir_sign = plane == 0 && !is_2d;
        let mut step = |pos_u16: u16| -> Result<()> {
            let pos = usize::from(pos_u16);
            let raw = levels[pos];
            let quant = raw.unsigned_abs();
            let negative = usize::from(raw < 0);
            if check_dir_sign {
                let (row, col) = (pos >> log2_w, pos & width_mask);
                if row == 0 || col == 0 {
                    match syntax.sign_cdf(tx, &grid, (row, col))? {
                        Some(cdf) => write_symbol_n::<2>(symbols, cdf, negative)?,
                        None => symbols.literal_bit(negative as u32)?,
                    }
                } else {
                    symbols.literal_bit(negative as u32)?;
                }
            } else {
                symbols.literal_bit(negative as u32)?;
            }
            if quant >= min_max_level {
                let (row, col) = (pos >> log2_w, pos & width_mask);
                let max_level = if grid.is_low_frequency(row, col, plane) {
                    max_lf
                } else {
                    max_hf
                };
                if quant >= max_level {
                    let x = (quant - max_level) >> tcq_shift;
                    write_golomb(symbols, x, hr_level_avg)?;
                    hr_level_avg = (x + hr_level_avg) >> 1;
                }
            }
            cul_level = (cul_level + quant).min(4);
            Ok(())
        };
        for &pos_u16 in grid.nonzero_positions() {
            step(pos_u16)?;
        }
        let dc_pos = usize::from(scan[0]);
        let dc_raw = levels[dc_pos];
        if dc_raw != 0 {
            let quant = dc_raw.unsigned_abs();
            let negative = usize::from(dc_raw < 0);
            if dc_pos == 0 {
                if plane == 0 {
                    match syntax.sign_cdf_origin(tx)? {
                        Some(cdf) => write_symbol_n::<2>(symbols, cdf, negative)?,
                        None => symbols.literal_bit(negative as u32)?,
                    }
                } else {
                    symbols.literal_bit(negative as u32)?;
                }
                dc_category = if dc_raw < 0 { 1 } else { 2 };
            } else {
                symbols.literal_bit(negative as u32)?;
            }
            if quant >= min_max_level {
                let (row, col) = (dc_pos >> log2_w, dc_pos & width_mask);
                let max_level = if grid.is_low_frequency(row, col, plane) {
                    max_lf
                } else {
                    max_hf
                };
                if quant >= max_level {
                    let x = (quant - max_level) >> tcq_shift;
                    write_golomb(symbols, x, hr_level_avg)?;
                }
            }
            cul_level = (cul_level + quant).min(4);
        }
        if let Some(slot) = grid_cache {
            *slot = Some(grid);
        }
        return Ok(CodedCoeffs {
            eob,
            cul_level: cul_level as u8,
            dc_category,
        });
    }
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let raw = levels[pos];
        if raw == 0 {
            continue;
        }
        let (row, col) = (pos >> log2_w, pos & (width - 1));
        let quant = raw.unsigned_abs();
        let negative = u8::from(raw < 0);
        if row == 0 || col == 0 {
            match syntax.sign_cdf(tx, &grid, (row, col))? {
                Some(cdf) => write_symbol_n::<2>(symbols, cdf, usize::from(negative))?,
                None => symbols.literal(u32::from(negative), 1)?,
            }
        } else {
            symbols.literal(u32::from(negative), 1)?;
        }
        let shift = u32::from(grid.hides(c));
        let is_lf = grid.is_low_frequency(row, col, plane);
        if let (_, Some(x)) = grid.split(c, quant >> shift, is_lf, plane) {
            write_golomb(symbols, x, hr_level_avg >> shift)?;
            hr_level_avg = ((x << shift) + hr_level_avg) >> 1;
        }
        if pos == 0 {
            dc_category = if raw < 0 { 1 } else { 2 };
        }
        cul_level = (cul_level + quant).min(4);
    }
    if let Some(slot) = grid_cache {
        *slot = Some(grid);
    }
    Ok(CodedCoeffs {
        eob,
        cul_level: cul_level as u8,
        dc_category,
    })
}

/// The § 5.20.7.27 FSC coefficients of luma IDTX block `tx`: the `eob` syntax
/// codes the positions from the first nonzero scan index `bob` to the end,
/// the levels follow in scan order from `bob` with the `idtx` rows, then each
/// nonzero level's `idtx_sign` and remainder.
#[cold]
#[inline(never)]
fn code_fsc_coeffs(
    syntax: &mut IntraTileSyntax,
    symbols: &mut impl SymbolSink,
    tx: &TransformBlock,
    levels: &[i32],
    eob_u_nonzero: bool,
) -> Result<CodedCoeffs> {
    let scan = coefficient_scan(tx)?;
    let seg_eob = scan.len();
    let coded_eob = coded_fsc_levels(tx, levels)?;
    write_symbol(
        symbols,
        syntax.txb_skip_cdf(tx, eob_u_nonzero)?,
        usize::from(coded_eob == 0),
    )?;
    if coded_eob == 0 {
        return Ok(CodedCoeffs::default());
    }
    let bob = seg_eob - coded_eob;
    write_eob(syntax, symbols, tx, coded_eob)?;
    syntax.code_luma_tx_type(tx, coded_eob, |cdf, value| {
        write_symbol(symbols, cdf, value)
    })?;
    let (log2_w, _) = adjusted_log2(tx.tx_size)?;
    let position = |c: usize| {
        let pos = usize::from(scan[c]);
        (pos, pos >> log2_w, pos & ((1 << log2_w) - 1))
    };
    let mut grid = CoeffLevels::for_block(tx)?;
    for c in bob..seg_eob {
        let (pos, row, col) = position(c);
        let level = levels[pos].unsigned_abs().min(FSC_MAX_LEVEL);
        let base = level.min(NUM_BASE_LEVELS + 1);
        let first = (c == bob).then_some((bob, seg_eob));
        let cdf = syntax.fsc_base_cdf(tx, &grid, (row, col), first)?;
        write_symbol(symbols, cdf, (base - u32::from(first.is_some())) as usize)?;
        if base > NUM_BASE_LEVELS {
            let cdf = syntax.fsc_br_cdf(tx, &grid, (row, col))?;
            write_symbol(symbols, cdf, (level - base) as usize)?;
        }
        grid.set(row, col, level)?;
    }
    let (mut cul_level, mut dc_category, mut hr_level_avg) = (0u32, 0u8, 0u32);
    for c in bob..seg_eob {
        let (pos, row, col) = position(c);
        let quant = levels[pos].unsigned_abs();
        if quant == 0 {
            continue;
        }
        let negative = levels[pos] < 0;
        let cdf = syntax.idtx_sign_cdf(tx, &grid, (row, col))?;
        write_symbol(symbols, cdf, usize::from(negative))?;
        grid.set_sign(row, col, negative)?;
        if quant >= FSC_MAX_LEVEL {
            let x = quant - FSC_MAX_LEVEL;
            write_golomb(symbols, x, hr_level_avg)?;
            hr_level_avg = (x + hr_level_avg) >> 1;
        }
        if pos == 0 {
            dc_category = if negative { 1 } else { 2 };
        }
        cul_level = (cul_level + quant).min(4);
    }
    Ok(CodedCoeffs {
        eob: coded_eob,
        cul_level: cul_level as u8,
        dc_category,
    })
}

/// Writes `eob_pt_*`, `eob_pt_*_extra`, `eob_extra`, and `eob_extra_bit` for `eob >= 1`.
pub(crate) fn write_eob(
    syntax: &mut IntraTileSyntax,
    symbols: &mut impl SymbolSink,
    tx: &TransformBlock,
    eob: usize,
) -> Result<()> {
    let eob_pt = if eob <= 2 {
        eob
    } else {
        (eob - 1).ilog2() as usize + 2
    };
    let (log2_w, log2_h) = adjusted_log2(tx.tx_size)?;
    let eob_multisize = log2_w + log2_h - 4;
    let symbol = (eob_pt - 1).min(LAST_PLAIN_EOB_PT_SYMBOL);
    write_symbol(symbols, syntax.eob_pt_cdf(tx.plane, tx.tx_size)?, symbol)?;
    if eob_multisize >= 4 && symbol == LAST_PLAIN_EOB_PT_SYMBOL {
        let extra_bits = if eob_multisize == 4 { 1 } else { 2 };
        symbols.literal((eob_pt - 8) as u32, extra_bits)?;
    }
    if eob_pt >= 3 {
        let offset = eob - ((1 << (eob_pt - 2)) + 1);
        let high = eob_pt - 3;
        write_symbol_n::<2>(symbols, syntax.eob_extra_cdf()?, (offset >> high) & 1)?;
        let low = offset & ((1 << high) - 1);
        symbols.literal(low as u32, high as u32)?;
    }
    Ok(())
}

/// Writes the § 5.20.7.28 remainder `x` under `predLevel` `pred_level`.
fn write_golomb(symbols: &mut impl SymbolSink, x: u32, pred_level: u32) -> Result<()> {
    let m = pred_level.checked_ilog2().unwrap_or(0).clamp(1, 6);
    let k = m + 1;
    let c_max = (m + 4).min(6);
    let q = x >> m;
    if q < c_max {
        symbols.unary(q, c_max)?;
        symbols.literal(x & ((1 << m) - 1), m)?;
    } else {
        symbols.unary(c_max, c_max)?;
        let shifted = x - (c_max << m) + (1 << k);
        let length = shifted.ilog2();
        symbols.unary(length - k, MAX_GOLOMB_PREFIX_BITS)?;
        symbols.literal(shifted - (1 << length), length)?;
    }
    Ok(())
}

#[expect(
    clippy::inline_always,
    reason = "measured: coefficient loop must inline symbol writes"
)]
#[inline(always)]
pub(crate) fn write_symbol(
    symbols: &mut (impl SymbolSink + ?Sized),
    cdf: &mut [u16],
    value: usize,
) -> Result<()> {
    let value = u8::try_from(value).map_err(|_| TileWriterError::Unsupported("symbol value"))?;
    symbols.symbol(cdf, Symbol::new(value))?;
    Ok(())
}

#[expect(
    clippy::inline_always,
    reason = "measured: coefficient loop must inline fixed-arity symbol writes"
)]
#[inline(always)]
pub(crate) fn write_symbol_n<const N: usize>(
    symbols: &mut impl SymbolSink,
    cdf: &mut [u16],
    value: usize,
) -> Result<()> {
    let value = u8::try_from(value).map_err(|_| TileWriterError::Unsupported("symbol value"))?;
    symbols.symbol_n::<N>(cdf, Symbol::new(value))?;
    Ok(())
}
