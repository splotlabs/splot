// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;

use super::{MotionVector, SPEC_MV, unsupported_at};
use crate::Result;
use crate::bitstream::tile_payload::{MvCdfSelector, TileCdfSubset};

const MAX_COL_TRUNCATED_UNARY_VAL: usize = 2;
const NUM_CTX_COL_MV_INDEX: usize = 4;
pub(crate) const MV_LOW: i32 = -(1 << 16);
pub(crate) const MV_UPP: i32 = 1 << 16;
/// Adaptive MVD index-to-magnitude table.
pub const AMVD_INDEX_TO_MVD: [i32; 9] = [0, 2, 4, 6, 8, 16, 32, 64, 128];
/// 8-pel MV precision.
pub const MV_PRECISION_EIGHT_PEL: u8 = 0;
/// 4-pel MV precision.
pub const MV_PRECISION_FOUR_PEL: u8 = 1;
pub(crate) const MV_PRECISION_TWO_PEL: u8 = 2;
/// 1-pel MV precision.
pub const MV_PRECISION_ONE_PEL: u8 = 3;
/// 1/2-pel MV precision.
pub const MV_PRECISION_HALF_PEL: u8 = 4;
/// 1/4-pel MV precision.
pub const MV_PRECISION_QUARTER_PEL: u8 = 5;
pub(crate) const MV_PRECISION_EIGHTH_PEL: u8 = 6;
pub(crate) const MV_INTRABC_CONTEXT: usize = 1;
const INTER_MV_CONTEXT: usize = 0;

macro_rules! rmv {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n ($($a)*) -> $t { $b } rmv! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b rmv! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } rmv! { $($r)* } };
}

pub_structs! {
    /// MV symbol reading configuration (precision and inter/IntraBC context).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct MvReadConfig { precision: u8, mv_ctx: usize }
}

impl MvReadConfig {
    rmv! {
        /// Inter MV read configuration at `precision`.
        pub const fn inter(precision: u8) -> Self => Self { precision, mv_ctx: INTER_MV_CONTEXT };
        /// IntraBC MV read configuration at `precision`.
        pub const fn intrabc(precision: u8) -> Self => Self { precision, mv_ctx: MV_INTRABC_CONTEXT };
        pub(crate) const fn precision(self) -> u8 => self.precision;
    }
}

/// Source of § 5.20.7.20 `read_mv` symbols.
pub trait MvSymbols {
    /// An `S()` symbol coded with the `read_mv` row of `selector`.
    fn symbol(
        &mut self,
        cdfs: &mut TileCdfSubset,
        selector: MvCdfSelector,
        tile_offset: ByteOffset,
    ) -> Result<u8>;
    /// The `L(1)` bit at step `i` of a class-2 `shell_class_offset`.
    fn class2_bit(&mut self, i: i32, tile_offset: ByteOffset) -> Result<u8>;
    /// The `ns(n)` column remainder.
    fn ns(&mut self, n: i32, tile_offset: ByteOffset) -> Result<i32>;
    /// The sign bit of the nonzero `component` (`0` row, `1` column) of difference `vector`.
    fn sign(&mut self, vector: usize, component: usize, tile_offset: ByteOffset) -> Result<u8>;
}

impl MvSymbols for SymbolDecoder<'_> {
    #[expect(clippy::inline_always, reason = "runs for each motion vector symbol")]
    #[inline(always)]
    fn symbol(
        &mut self,
        cdfs: &mut TileCdfSubset,
        selector: MvCdfSelector,
        tile_offset: ByteOffset,
    ) -> Result<u8> {
        read_symbol(cdfs, self, selector, tile_offset)
    }
    #[inline]
    fn class2_bit(&mut self, _i: i32, _tile_offset: ByteOffset) -> Result<u8> {
        Ok(u8::from(self.read_bool_trusted()))
    }
    #[inline]
    fn ns(&mut self, n: i32, tile_offset: ByteOffset) -> Result<i32> {
        read_ns(self, n, tile_offset)
    }
    #[inline]
    fn sign(&mut self, _vector: usize, _component: usize, _tile_offset: ByteOffset) -> Result<u8> {
        Ok(u8::from(self.read_bool_trusted()))
    }
}

rmv! {
    /// The joint shell classes of shell set `0` at `precision`.
    pub const fn shell_set0_classes(precision: u8) -> i32 => ((11 + precision) >> 1) as i32;
    pub(crate) const fn mv_clamp_to_integer(v: i32) -> i32 => if v < MV_LOW + 1 { MV_LOW + 8 } else if v > MV_UPP - 1 { MV_UPP - 8 } else { v };

    /// Rounds `mv` down to `precision`.
    pub fn lower_mv_precision(precision: u8, mv: MotionVector) -> MotionVector => {
        if precision >= MV_PRECISION_EIGHTH_PEL { return mv; }
        let bits = u32::from(MV_PRECISION_EIGHTH_PEL - precision);
        let radix = 1i32 << bits;
        let round = |c: i32| {
            let a = c.abs();
            let q = ((a - 1 + (radix >> 1)) >> bits) << bits;
            let r = if c >= 0 { q } else { -q };
            if q != a { r.clamp(MV_LOW + radix, MV_UPP - radix) } else { r }
        };
        MotionVector { row: round(mv.row), col: round(mv.col) }
    };

    /// Reads an AMVD block MVD.
    pub fn read_newmv_amvd_block_mvd[S: MvSymbols + ?Sized](cdfs: &mut TileCdfSubset, symbols: &mut S, off: ByteOffset) -> Result<MotionVector> => {
        let joint = symbols.symbol(cdfs, MvCdfSelector::AmvdJoint, off)?;
        let mut comp = |c: usize, on: bool| -> Result<i32> {
            if !on { return Ok(0); }
            amvd_index_to_mvd(usize::from(symbols.symbol(cdfs, MvCdfSelector::AmvdIndex { comp: c }, off)?) + 1, off)
        };
        Ok(MotionVector { row: comp(0, matches!(joint, 2 | 3))?, col: comp(1, matches!(joint, 1 | 3))? })
    };
    fn amvd_index_to_mvd(index: usize, off: ByteOffset) -> Result<i32> => AMVD_INDEX_TO_MVD.get(index).copied().ok_or_else(|| mv_symbol_error(off));

    pub(crate) fn read_newmv_block_mvd_with_config(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, off: ByteOffset, cfg: MvReadConfig) -> Result<MotionVector> => {
        let diff = read_newmv_block_mvd_magnitude_with_config(cdfs, symbols, off, cfg)?;
        apply_inter_mvd_signs(diff, symbols, off, cfg, false, 1)
    };

    /// Reads unsigned MVD magnitudes under `config`.
    pub fn read_newmv_block_mvd_magnitude_with_config[S: MvSymbols + ?Sized](cdfs: &mut TileCdfSubset, symbols: &mut S, off: ByteOffset, cfg: MvReadConfig) -> Result<MotionVector> => {
        validate_config(cfg, off)?;
        let (row, col) = read_shell_diff(cdfs, symbols, off, cfg)?;
        Ok(MotionVector { row, col })
    };

    /// Applies signs to a single MVD magnitude.
    pub fn apply_inter_mvd_signs[S: MvSymbols + ?Sized](magnitude: MotionVector, symbols: &mut S, off: ByteOffset, cfg: MvReadConfig, derive_last: bool, thresh: usize) -> Result<MotionVector> => {
        let [signed] = apply_inter_mvd_sign_vector_set([magnitude], symbols, off, cfg, derive_last, thresh)?;
        Ok(signed)
    };

    /// Applies signs to a pair of MVD magnitudes.
    pub fn apply_inter_mvd_sign_pair[S: MvSymbols + ?Sized](first: MotionVector, second: MotionVector, symbols: &mut S, off: ByteOffset, cfg: MvReadConfig, derive_last: bool, thresh: usize) -> Result<(MotionVector, MotionVector)> => {
        let [a, b] = apply_inter_mvd_sign_vector_set([first, second], symbols, off, cfg, derive_last, thresh)?;
        Ok((a, b))
    };

    fn apply_inter_mvd_sign_vector_set[S: MvSymbols + ?Sized, const N: usize](mut vectors: [MotionVector; N], symbols: &mut S, off: ByteOffset, cfg: MvReadConfig, derive_last: bool, thresh: usize) -> Result<[MotionVector; N]> => {
        validate_config(cfg, off)?;
        let shift = u32::from(MV_PRECISION_EIGHTH_PEL - cfg.precision());
        let (mut nonzero, mut sum, mut last_nz) = (0usize, 0i32, None);
        for (vi, v) in vectors.iter().enumerate() {
            for (ci, comp) in [v.row, v.col].into_iter().enumerate() {
                if comp < 0 { return Err(mv_overflow(off)); }
                if comp != 0 { nonzero += 1; sum += comp >> shift; last_nz = Some((vi, ci)); }
            }
        }
        let derive = derive_last && nonzero >= thresh;
        for (vi, v) in vectors.iter_mut().enumerate() {
            for (ci, slot) in [&mut v.row, &mut v.col].into_iter().enumerate() {
                if *slot == 0 { continue; }
                let sign = if derive && last_nz == Some((vi, ci)) {
                    u8::try_from(sum & 1).map_err(|_| mv_overflow(off))?
                } else {
                    symbols.sign(vi, ci, off)?
                };
                if sign != 0 { *slot = -*slot; }
            }
        }
        Ok(vectors)
    };

    fn read_shell_diff[S: MvSymbols + ?Sized](cdfs: &mut TileCdfSubset, symbols: &mut S, off: ByteOffset, cfg: MvReadConfig) -> Result<(i32, i32)> => {
        let (mv_ctx, prec) = (cfg.mv_ctx, cfg.precision);
        let shell_set = symbols.symbol(cdfs, MvCdfSelector::JointShellSet { mv_ctx }, off)?;
        let raw = symbols.symbol(cdfs, MvCdfSelector::JointShellClass { precision: usize::from(prec), shell_set: usize::from(shell_set), mv_ctx }, off)?;
        let mut sc = i32::from(raw);
        if shell_set != 0 {
            sc += shell_set0_classes(prec);
            if prec == MV_PRECISION_EIGHTH_PEL && raw == 7 {
                sc += i32::from(symbols.symbol(cdfs, MvCdfSelector::JointShellLastTwo { mv_ctx }, off)?);
            }
        }
        let base = if sc == 0 { 0 } else { 1i32.checked_shl(sc as u32).ok_or_else(|| mv_overflow(off))? };
        let shell_idx = base + read_shell_class_offset(cdfs, symbols, sc, off, cfg)?;
        if shell_idx <= 0 { return Ok((0, 0)); }
        let dc = read_col_split(cdfs, symbols, shell_idx, sc, off, cfg)?;
        let shift = u32::from(MV_PRECISION_EIGHTH_PEL - prec);
        Ok(((shell_idx - dc).checked_shl(shift).ok_or_else(|| mv_overflow(off))?, dc.checked_shl(shift).ok_or_else(|| mv_overflow(off))?))
    };

    fn read_shell_class_offset[S: MvSymbols + ?Sized](cdfs: &mut TileCdfSubset, symbols: &mut S, sc: i32, off: ByteOffset, cfg: MvReadConfig) -> Result<i32> => {
        let mv_ctx = cfg.mv_ctx;
        if sc < 2 {
            return Ok(i32::from(symbols.symbol(cdfs, MvCdfSelector::ShellOffsetLowClass { mv_ctx, shell_class: sc as usize }, off)?));
        }
        if sc == 2 {
            let mut val = 0i32;
            for i in 0..3 {
                val = if i == 0 { i32::from(symbols.symbol(cdfs, MvCdfSelector::ShellOffsetClass2 { mv_ctx }, off)?) }
                    else { i32::from(symbols.class2_bit(i, off)?) + i };
                if val == i { break; }
            }
            return Ok(val);
        }
        let mut val = 0i32;
        for i in 0..sc {
            let bit = symbols.symbol(cdfs, MvCdfSelector::ShellOffsetOtherClass { mv_ctx, i: i as usize }, off)?;
            val |= i32::from(bit).checked_shl(i as u32).ok_or_else(|| mv_overflow(off))?;
        }
        Ok(val)
    };

    fn read_col_split[S: MvSymbols + ?Sized](cdfs: &mut TileCdfSubset, symbols: &mut S, shell_idx: i32, sc: i32, off: ByteOffset, cfg: MvReadConfig) -> Result<i32> => {
        let (mv_ctx, mut col, max_pair) = (cfg.mv_ctx, 0i32, shell_idx >> 1);
        if max_pair > 0 {
            for i in 0..max_pair.min(MAX_COL_TRUNCATED_UNARY_VAL as i32) {
                let g = symbols.symbol(cdfs, MvCdfSelector::ColMvGreater { mv_ctx, i: i as usize }, off)?;
                col = i + i32::from(g);
                if g == 0 { break; }
            }
            if max_pair > MAX_COL_TRUNCATED_UNARY_VAL as i32 && col == MAX_COL_TRUNCATED_UNARY_VAL as i32 {
                col = symbols.ns(max_pair - 1, off)? + MAX_COL_TRUNCATED_UNARY_VAL as i32;
            }
        }
        if col == max_pair && (shell_idx & 1) == 0 { return Ok(max_pair); }
        let idx = symbols.symbol(cdfs, MvCdfSelector::ColMvIndex { mv_ctx, ctx: (sc as usize).min(NUM_CTX_COL_MV_INDEX - 1) }, off)?;
        Ok(if idx == 0 { col } else { shell_idx - col })
    };

    fn validate_config(cfg: MvReadConfig, off: ByteOffset) -> Result<()> => match cfg.precision {
        MV_PRECISION_EIGHT_PEL | MV_PRECISION_FOUR_PEL | MV_PRECISION_ONE_PEL | MV_PRECISION_HALF_PEL | MV_PRECISION_QUARTER_PEL | MV_PRECISION_EIGHTH_PEL => Ok(()),
        _ => Err(mv_overflow(off)),
    };

    fn read_ns(symbols: &mut SymbolDecoder<'_>, n: i32, off: ByteOffset) -> Result<i32> => {
        if n <= 1 { return Ok(0); }
        let n_u = u32::try_from(n).map_err(|_| mv_overflow(off))?;
        let w = n_u.ilog2() + 1;
        let v = if w - 1 == 0 { 0 } else { symbols.read_literal(w - 1).map_err(|_| mv_symbol_error(off))? };
        let m = (1u32 << w) - n_u;
        let res = if v < m { v } else { (v << 1) - m + u32::from(symbols.read_bool().map_err(|_| mv_symbol_error(off))?) };
        i32::try_from(res).map_err(|_| mv_overflow(off))
    };

    #[inline(always)]
    fn read_symbol(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sel: MvCdfSelector, off: ByteOffset) -> Result<u8> => {
        cdfs.block_rows_mut().read_mv.read(symbols, sel).ok_or_else(|| mv_symbol_error(off))
    };

    fn mv_symbol_error(off: ByteOffset) -> crate::error::DecodeError => unsupported_at("inter_mv_symbol_parse", off, "minimal inter decode could not parse a §5.20.7.20 read_mv symbol from the tile payload", SPEC_MV);
    fn mv_overflow(off: ByteOffset) -> crate::error::DecodeError => unsupported_at("inter_mv_overflow", off, "minimal inter decode read_mv magnitude overflowed the supported motion-vector range", SPEC_MV);
}

#[cfg(test)]
mod tests;
