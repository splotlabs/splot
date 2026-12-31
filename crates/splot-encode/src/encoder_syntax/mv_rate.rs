// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile-cached CDF bit-cost estimator for motion vector differences, adaptive
//! MVD, per-block precision, MVD sign derivation, and DRL indices.

use crate::rd::{Bits, row_costs};
use splot_decode::codec_shared::prediction::inter::read_mv::{
    AMVD_INDEX_TO_MVD, MV_PRECISION_HALF_PEL, MV_PRECISION_ONE_PEL, MV_PRECISION_QUARTER_PEL,
    lower_mv_precision, shell_set0_classes,
};
use splot_decode::codec_shared::tile_payload::cdf::{
    MvCdfSelector, TileCdfSelector, TileCdfSubset,
};

use super::{MV_PRECISION_EIGHTH_PEL, MotionVector};

const PRECISIONS: [usize; 6] = [0, 1, 3, 4, 5, 6];
const DRL_CONTEXTS: usize = 5;
const DRL_BANKS: usize = 3;
const MAX_SMALL_SHELL: usize = 64;
const MAX_SMALL_PAIR: usize = 15;
const MAX_SHELL_OTHER_BITS: usize = 16;

/// Block-level coding context for [`MvRateLut::mvd_bits`] and
/// [`MvRateLut::sign_derive_discount_q8`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MvRateContext {
    pub frame_precision: u8,
    pub per_block_precision: bool,
    pub use_amvd_frame: bool,
    pub mvd_sign_derive: bool,
    pub allow_scc: bool,
    pub is_compound: bool,
    pub motion_simple: bool,
    pub ref_mv_idx: u8,
}

/// Tile-cached CDF bit costs (in Q8 `Bits` units) for inter MV syntax.
#[derive(Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "Q8 fixed-point bit-cost LUT tables use explicit _q8 units"
)]
pub(crate) struct MvRateLut {
    pub(crate) shell_q8: [[u32; MAX_SMALL_SHELL]; 7],
    pub(crate) col_split_q8: [[u32; MAX_SMALL_PAIR + 1]; MAX_SMALL_PAIR + 1],
    pub(crate) amvd_joint_q8: [u32; 4],
    pub(crate) amvd_idx_q8: [[u32; 8]; 2],
    pub(crate) use_amvd_q8: [u32; 2],
    pub(crate) drl_q8: [[u32; 6]; 16],
    drl_max_q8: [[u32; 6]; 16],
    joint_shell_set_q8: [u32; 2],
    joint_shell_class_q8: [[[u32; 8]; 2]; 7],
    joint_shell_last_two_q8: [u32; 2],
    shell_offset_other_q8: [[u32; 2]; MAX_SHELL_OTHER_BITS],
    col_greater_q8: [[u32; 2]; 2],
    col_index_q8: [[u32; 2]; 4],
    use_mpp_q8: [u32; 2],
    pb_prec_q8: [[u32; 3]; 3],
}

impl Default for MvRateLut {
    fn default() -> Self {
        Self::from_cdfs(
            &mut splot_decode::codec_shared::tile_payload::FrameCdfSubset::from_defaults()
                .tile_copy(),
        )
    }
}

impl MvRateLut {
    /// Builds an [`MvRateLut`] initialized from `cdfs` at tile start.
    pub(crate) fn from_cdfs(cdfs: &mut TileCdfSubset) -> Self {
        let mut lut = Self {
            shell_q8: [[0; MAX_SMALL_SHELL]; 7],
            col_split_q8: [[0; MAX_SMALL_PAIR + 1]; MAX_SMALL_PAIR + 1],
            amvd_joint_q8: [0; 4],
            amvd_idx_q8: [[0; 8]; 2],
            use_amvd_q8: [0; 2],
            drl_q8: [[0; 6]; 16],
            drl_max_q8: [[0; 6]; 16],
            joint_shell_set_q8: [0; 2],
            joint_shell_class_q8: [[[0; 8]; 2]; 7],
            joint_shell_last_two_q8: [0; 2],
            shell_offset_other_q8: [[0; 2]; MAX_SHELL_OTHER_BITS],
            col_greater_q8: [[0; 2]; 2],
            col_index_q8: [[0; 2]; 4],
            use_mpp_q8: [0; 2],
            pb_prec_q8: [[0; 3]; 3],
        };
        lut.refresh(cdfs);
        lut
    }

    /// Recomputes cached Q8 symbol costs from the tile-owned `cdfs`.
    pub(crate) fn refresh(&mut self, cdfs: &mut TileCdfSubset) {
        read_row_q8(
            cdfs,
            TileCdfSelector::ReadMv(MvCdfSelector::JointShellSet { mv_ctx: 0 }),
            &mut self.joint_shell_set_q8,
        );
        read_row_q8(
            cdfs,
            TileCdfSelector::ReadMv(MvCdfSelector::JointShellLastTwo { mv_ctx: 0 }),
            &mut self.joint_shell_last_two_q8,
        );
        let mut low_class = [[0u32; 2]; 2];
        for (sc, row) in low_class.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::ReadMv(MvCdfSelector::ShellOffsetLowClass {
                    mv_ctx: 0,
                    shell_class: sc,
                }),
                row,
            );
        }
        let mut class2 = [0u32; 2];
        read_row_q8(
            cdfs,
            TileCdfSelector::ReadMv(MvCdfSelector::ShellOffsetClass2 { mv_ctx: 0 }),
            &mut class2,
        );
        for (i, row) in self.shell_offset_other_q8.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::ReadMv(MvCdfSelector::ShellOffsetOtherClass { mv_ctx: 0, i }),
                row,
            );
        }
        for precision in PRECISIONS {
            for shell_set in 0..2 {
                read_row_q8(
                    cdfs,
                    TileCdfSelector::ReadMv(MvCdfSelector::JointShellClass {
                        precision,
                        shell_set,
                        mv_ctx: 0,
                    }),
                    &mut self.joint_shell_class_q8[precision][shell_set],
                );
            }
            let set0 = shell_set0_classes(precision as u8).unsigned_abs() as usize;
            for shell in 0..MAX_SMALL_SHELL {
                let sc = if shell < 2 { 0 } else { shell.ilog2() as usize };
                let offset = if sc == 0 { shell } else { shell - (1 << sc) };
                let shell_set = usize::from(sc >= set0);
                let raw = sc.saturating_sub(set0 * shell_set).min(7);
                let mut cost = self.joint_shell_set_q8[shell_set]
                    + self.joint_shell_class_q8[precision][shell_set][raw];
                match sc.cmp(&2) {
                    core::cmp::Ordering::Less => {
                        cost += low_class[sc][offset];
                    }
                    core::cmp::Ordering::Equal => {
                        cost += class2[usize::from(offset > 0)] + (offset.min(2) as u32) * 256;
                    }
                    core::cmp::Ordering::Greater => {
                        for i in 0..sc {
                            cost += self.shell_offset_other_q8[i][(offset >> i) & 1];
                        }
                    }
                }
                self.shell_q8[precision][shell] = cost;
            }
        }
        for (i, row) in self.col_greater_q8.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::ReadMv(MvCdfSelector::ColMvGreater { mv_ctx: 0, i }),
                row,
            );
        }
        for (ctx, row) in self.col_index_q8.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::ReadMv(MvCdfSelector::ColMvIndex { mv_ctx: 0, ctx }),
                row,
            );
        }
        for max_pair in 0..=MAX_SMALL_PAIR {
            for low in 0..=max_pair {
                self.col_split_q8[max_pair][low] =
                    self.col_split_prefix_uncached(max_pair as u32, low as u32);
            }
        }
        read_row_q8(
            cdfs,
            TileCdfSelector::ReadMv(MvCdfSelector::AmvdJoint),
            &mut self.amvd_joint_q8,
        );
        for (comp, row) in self.amvd_idx_q8.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::ReadMv(MvCdfSelector::AmvdIndex { comp }),
                row,
            );
        }
        read_row_q8(
            cdfs,
            TileCdfSelector::UseAmvd { index: 4, ctx: 0 },
            &mut self.use_amvd_q8,
        );
        read_row_q8(
            cdfs,
            TileCdfSelector::UseMostProbablePrecision { ctx: 0 },
            &mut self.use_mpp_q8,
        );
        for (frame_ctx, row) in self.pb_prec_q8.iter_mut().enumerate() {
            read_row_q8(
                cdfs,
                TileCdfSelector::PbMvPrecision { ctx: 0, frame_ctx },
                row,
            );
        }
        for ctx in 0..DRL_CONTEXTS {
            let mut bank_costs = [[0u32; 2]; DRL_BANKS];
            for (idx, row) in bank_costs.iter_mut().enumerate() {
                read_row_q8(cdfs, TileCdfSelector::DrlMode { idx, ctx }, row);
            }
            let mut prefix = 0u32;
            for drl in 0..self.drl_q8[ctx].len() {
                let bank = &bank_costs[drl.min(DRL_BANKS - 1)];
                self.drl_q8[ctx][drl] = prefix + bank[0];
                self.drl_max_q8[ctx][drl] = prefix;
                prefix += bank[1];
            }
        }
    }

    /// Returns `256` (`1` bit) iff AV2 § 5.20.7.13 `is_mvd_sign_derive_allowed`
    /// holds for a non-AMVD difference at `prec` and `nnz >= thresh`.
    pub(crate) const fn sign_derive_discount_q8(
        ctx: MvRateContext,
        prec: u8,
        thresh: usize,
        nnz: usize,
    ) -> u32 {
        if ctx.mvd_sign_derive
            && ctx.frame_precision <= MV_PRECISION_QUARTER_PEL
            && prec < MV_PRECISION_QUARTER_PEL
            && !ctx.allow_scc
            && ctx.motion_simple
            && (!ctx.is_compound || ctx.ref_mv_idx == 0)
            && nnz >= thresh
        {
            256
        } else {
            0
        }
    }

    /// Estimated Q8 bit cost of coding `(mv - effective_pred)` at `prec` under
    /// `ctx`, including `use_amvd = 0` and per-block precision syntax when
    /// enabled in `ctx`.
    pub(crate) fn mvd_bits(
        &self,
        mv: MotionVector,
        pred: MotionVector,
        prec: u8,
        ctx: MvRateContext,
    ) -> Bits {
        if !is_valid_inter_precision(prec) {
            return Bits::IMPOSSIBLE;
        }
        let mut prefix_q8 = 0u32;
        if ctx.use_amvd_frame {
            prefix_q8 += self.use_amvd_q8[0];
        }
        if ctx.per_block_precision && ctx.frame_precision >= MV_PRECISION_HALF_PEL {
            if prec == ctx.frame_precision {
                prefix_q8 += self.use_mpp_q8[1];
            } else if let Some(pb) = pb_mv_precision_index(ctx.frame_precision, prec) {
                let frame_ctx = usize::from(ctx.frame_precision - MV_PRECISION_HALF_PEL);
                prefix_q8 += self.use_mpp_q8[0] + self.pb_prec_q8[frame_ctx][pb];
            } else {
                return Bits::IMPOSSIBLE;
            }
        }
        let effective_pred = if prec < MV_PRECISION_HALF_PEL {
            lower_mv_precision(prec, pred)
        } else {
            pred
        };
        let shift = u32::from(MV_PRECISION_EIGHTH_PEL.saturating_sub(prec));
        let d_row = mv.row.abs_diff(effective_pred.row) >> shift;
        let d_col = mv.col.abs_diff(effective_pred.col) >> shift;
        let shell = d_row.saturating_add(d_col);
        if shell >= 131_072 {
            return Bits::IMPOSSIBLE;
        }
        let mut cost = prefix_q8 + self.shell_bits_q8(prec, shell);
        if shell > 0 {
            let low = d_col.min(d_row);
            let max_pair = shell >> 1;
            let sc = if shell < 2 { 0 } else { shell.ilog2() };
            cost += if max_pair <= MAX_SMALL_PAIR as u32 {
                self.col_split_q8[max_pair as usize][low as usize]
            } else {
                self.col_split_prefix_uncached(max_pair, low)
            };
            if !(low == max_pair && (shell & 1) == 0) {
                cost += self.col_index_q8[(sc as usize).min(3)][usize::from(d_col > d_row)];
            }
        }
        let nnz = usize::from(d_row != 0) + usize::from(d_col != 0);
        let sign_q8 = (nnz as u32) * 256 - Self::sign_derive_discount_q8(ctx, prec, 1, nnz);
        Bits(u64::from(cost + sign_q8))
    }

    /// Estimated Q8 bit cost of coding an adaptive-MVD difference `(mv - pred)`,
    /// including `use_amvd = 1`; `None` if off the `AMVD_INDEX_TO_MVD` steps.
    #[cfg_attr(not(test), expect(dead_code, reason = "called by AMVD motion search"))]
    pub(crate) fn amvd_bits(&self, mv: MotionVector, pred: MotionVector) -> Option<Bits> {
        let dr = mv.row.checked_sub(pred.row)?;
        let dc = mv.col.checked_sub(pred.col)?;
        let find_idx = |d: i32| -> Option<Option<usize>> {
            if d == 0 {
                return Some(None);
            }
            AMVD_INDEX_TO_MVD[1..]
                .iter()
                .position(|&step| step == d.abs())
                .map(Some)
        };
        let ir = find_idx(dr)?;
        let ic = find_idx(dc)?;
        let joint = 2 * usize::from(dr != 0) + usize::from(dc != 0);
        let mut cost = self.use_amvd_q8[1] + self.amvd_joint_q8[joint];
        if let Some(idx) = ir {
            cost += self.amvd_idx_q8[0][idx] + 256;
        }
        if let Some(idx) = ic {
            cost += self.amvd_idx_q8[1][idx] + 256;
        }
        Some(Bits(u64::from(cost)))
    }

    /// Estimated Q8 bit cost of `RefMvIdx = drl_idx` under `new_mv_ctx` and `drl_cap`
    /// (`drl_count`), omitting the stop symbol when `drl_idx == drl_cap - 1`.
    pub(crate) fn drl_bits(&self, new_mv_ctx: usize, drl_idx: usize, drl_cap: usize) -> Bits {
        let ctx = new_mv_ctx.min(DRL_CONTEXTS - 1);
        let idx = drl_idx.min(self.drl_q8[ctx].len() - 1);
        let max_drl = drl_cap.saturating_sub(1);
        let q8 = if drl_cap > 0 && drl_idx >= max_drl {
            self.drl_max_q8[ctx][idx]
        } else {
            self.drl_q8[ctx][idx]
        };
        Bits(u64::from(q8))
    }

    fn shell_bits_q8(&self, prec: u8, shell: u32) -> u32 {
        let p = usize::from(prec);
        if shell < MAX_SMALL_SHELL as u32 {
            return self.shell_q8[p][shell as usize];
        }
        let sc = shell.ilog2() as usize;
        let offset = shell - (1 << sc);
        let set0 = shell_set0_classes(prec).unsigned_abs() as usize;
        let shell_set = usize::from(sc >= set0);
        let raw = sc.saturating_sub(set0 * shell_set).min(7);
        let mut cost =
            self.joint_shell_set_q8[shell_set] + self.joint_shell_class_q8[p][shell_set][raw];
        if shell_set != 0 && prec == MV_PRECISION_EIGHTH_PEL && raw == 7 {
            let last_two = sc.saturating_sub(set0 + 7).min(1);
            cost += self.joint_shell_last_two_q8[last_two];
        }
        let cdf_bits = sc.min(MAX_SHELL_OTHER_BITS);
        for i in 0..cdf_bits {
            cost += self.shell_offset_other_q8[i][((offset >> i) & 1) as usize];
        }
        if sc > cdf_bits {
            cost += ((sc - cdf_bits) as u32) * 256;
        }
        cost
    }

    fn col_split_prefix_uncached(&self, max_pair: u32, low: u32) -> u32 {
        if max_pair == 0 {
            return 0;
        }
        if low == 0 {
            return self.col_greater_q8[0][0];
        }
        let first = self.col_greater_q8[0][1];
        if max_pair == 1 {
            return first;
        }
        if low == 1 {
            return first + self.col_greater_q8[1][0];
        }
        let second = self.col_greater_q8[1][1];
        if max_pair == 2 {
            return first + second;
        }
        first + second + ns_cost_q8(max_pair - 1, low - 2)
    }
}

const fn is_valid_inter_precision(prec: u8) -> bool {
    matches!(prec, 0 | 1 | 3 | 4 | 5 | 6)
}

const fn pb_mv_precision_index(frame_precision: u8, prec: u8) -> Option<usize> {
    match (frame_precision, prec) {
        (MV_PRECISION_EIGHTH_PEL, MV_PRECISION_HALF_PEL)
        | (MV_PRECISION_QUARTER_PEL | MV_PRECISION_HALF_PEL, MV_PRECISION_ONE_PEL) => Some(0),
        (MV_PRECISION_EIGHTH_PEL, MV_PRECISION_ONE_PEL)
        | (MV_PRECISION_QUARTER_PEL | MV_PRECISION_HALF_PEL, 1) => Some(1),
        (MV_PRECISION_EIGHTH_PEL, 1) | (MV_PRECISION_QUARTER_PEL | MV_PRECISION_HALF_PEL, 0) => {
            Some(2)
        }
        _ => None,
    }
}

fn ns_cost_q8(n: u32, v: u32) -> u32 {
    if n <= 1 {
        return 0;
    }
    let w = n.ilog2() + 1;
    let m = (1u32 << w) - n;
    let bits = if v < m { w - 1 } else { w };
    bits * 256
}

fn read_row_q8(cdfs: &mut TileCdfSubset, selector: TileCdfSelector, out: &mut [u32]) {
    let Ok(row) = cdfs.row_mut(selector) else {
        out.fill(256);
        return;
    };
    for (dst, bits) in out.iter_mut().zip(row_costs(row)) {
        *dst = bits.0.min(u32::MAX as u64) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::CdfJournal;
    use crate::encoder_syntax::encoder_leaf::MvdCoding;
    use crate::encoder_syntax::mv::write_mvds;
    use crate::rd::coeff_rate::RateSink;
    use crate::symbol_encoder::SymbolSink;
    use splot_core::symbol::Symbol;
    use splot_decode::codec_shared::prediction::inter::read_mv::{
        MV_PRECISION_EIGHT_PEL, MV_PRECISION_FOUR_PEL,
    };
    use splot_decode::codec_shared::tile_payload::FrameCdfSubset;

    fn exact_mvd_rate(
        cdfs: &TileCdfSubset,
        mv: MotionVector,
        pred: MotionVector,
        prec: u8,
        ctx: MvRateContext,
    ) -> Bits {
        let mut cdfs = cdfs.clone();
        let mut journal = CdfJournal::new(&cdfs);
        let mut sink = RateSink::adapting();
        if ctx.use_amvd_frame {
            let row = cdfs
                .row_mut(TileCdfSelector::UseAmvd { index: 4, ctx: 0 })
                .unwrap();
            sink.symbol(row, Symbol::new(0)).unwrap();
        }
        if ctx.per_block_precision && ctx.frame_precision >= MV_PRECISION_HALF_PEL {
            let mpp = u8::from(prec == ctx.frame_precision);
            let row = cdfs
                .row_mut(TileCdfSelector::UseMostProbablePrecision { ctx: 0 })
                .unwrap();
            sink.symbol(row, Symbol::new(mpp)).unwrap();
            if mpp == 0 {
                let pb = pb_mv_precision_index(ctx.frame_precision, prec).unwrap() as u8;
                let frame_ctx = usize::from(ctx.frame_precision - MV_PRECISION_HALF_PEL);
                let row = cdfs
                    .row_mut(TileCdfSelector::PbMvPrecision { ctx: 0, frame_ctx })
                    .unwrap();
                sink.symbol(row, Symbol::new(pb)).unwrap();
            }
        }
        let eff_pred = if prec < MV_PRECISION_HALF_PEL {
            lower_mv_precision(prec, pred)
        } else {
            pred
        };
        let mvd = MotionVector {
            row: mv.row - eff_pred.row,
            col: mv.col - eff_pred.col,
        };
        let coding = MvdCoding {
            precision: prec,
            use_amvd: false,
            derive_sign: ctx.mvd_sign_derive
                && ctx.frame_precision <= MV_PRECISION_QUARTER_PEL
                && prec < MV_PRECISION_QUARTER_PEL
                && !ctx.allow_scc
                && ctx.motion_simple,
            derive_threshold: 1,
        };
        write_mvds((&mut cdfs, &mut journal), coding, &[mvd], &mut sink).unwrap();
        sink.bits
    }

    #[test]
    fn mv_rate_lut_matches_rate_sink_across_precisions_and_large_shells() {
        let mut base_cdfs = FrameCdfSubset::from_defaults().tile_copy();
        let lut = MvRateLut::from_cdfs(&mut base_cdfs);
        let pred = MotionVector { row: 11, col: -19 };
        let precisions = [
            MV_PRECISION_EIGHT_PEL,
            MV_PRECISION_FOUR_PEL,
            MV_PRECISION_ONE_PEL,
            MV_PRECISION_HALF_PEL,
            MV_PRECISION_QUARTER_PEL,
            MV_PRECISION_EIGHTH_PEL,
        ];
        for &prec in &precisions {
            let step = 1i32 << (MV_PRECISION_EIGHTH_PEL - prec);
            let eff_pred = if prec < MV_PRECISION_HALF_PEL {
                lower_mv_precision(prec, pred)
            } else {
                pred
            };
            let ctx = MvRateContext {
                frame_precision: prec,
                per_block_precision: false,
                use_amvd_frame: false,
                mvd_sign_derive: false,
                allow_scc: false,
                is_compound: false,
                motion_simple: true,
                ref_mv_idx: 0,
            };
            for (dr, dc) in [
                (0, 0),
                (0, 1),
                (1, 0),
                (1, -1),
                (3, 5),
                (-15, 19),
                (32, -31),
                (64, 17),
                (-129, 73),
                (511, -300),
                (2000, -1500),
            ] {
                let mv = MotionVector {
                    row: eff_pred.row + dr * step,
                    col: eff_pred.col + dc * step,
                };
                if mv.row.abs() > 65_000 || mv.col.abs() > 65_000 {
                    continue;
                }
                let est = lut.mvd_bits(mv, pred, prec, ctx);
                let exact = exact_mvd_rate(&base_cdfs, mv, pred, prec, ctx);
                let diff = est.0.abs_diff(exact.0);
                assert!(
                    diff < 128,
                    "prec={prec} dr={dr} dc={dc}: est={} exact={} diff={diff}",
                    est.0,
                    exact.0
                );
            }
        }
        assert_eq!(
            lut.mvd_bits(
                pred,
                pred,
                2,
                MvRateContext {
                    frame_precision: 6,
                    per_block_precision: false,
                    use_amvd_frame: false,
                    mvd_sign_derive: false,
                    allow_scc: false,
                    is_compound: false,
                    motion_simple: true,
                    ref_mv_idx: 0,
                }
            ),
            Bits::IMPOSSIBLE
        );
    }

    #[test]
    fn mv_rate_lut_matches_rate_sink_for_flex_mvres_sign_derive_and_amvd() {
        let mut base_cdfs = FrameCdfSubset::from_defaults().tile_copy();
        let lut = MvRateLut::from_cdfs(&mut base_cdfs);
        let pred = MotionVector { row: 12, col: -20 };
        for (frame_prec, coarse_prec) in [
            (MV_PRECISION_EIGHTH_PEL, MV_PRECISION_HALF_PEL),
            (MV_PRECISION_EIGHTH_PEL, MV_PRECISION_ONE_PEL),
            (MV_PRECISION_EIGHTH_PEL, MV_PRECISION_FOUR_PEL),
            (MV_PRECISION_QUARTER_PEL, MV_PRECISION_ONE_PEL),
            (MV_PRECISION_QUARTER_PEL, MV_PRECISION_FOUR_PEL),
            (MV_PRECISION_QUARTER_PEL, MV_PRECISION_EIGHT_PEL),
        ] {
            let ctx = MvRateContext {
                frame_precision: frame_prec,
                per_block_precision: true,
                use_amvd_frame: true,
                mvd_sign_derive: true,
                allow_scc: false,
                is_compound: false,
                motion_simple: true,
                ref_mv_idx: 0,
            };
            let step = 1i32 << (MV_PRECISION_EIGHTH_PEL - coarse_prec);
            let eff_pred = if coarse_prec < MV_PRECISION_HALF_PEL {
                lower_mv_precision(coarse_prec, pred)
            } else {
                pred
            };
            let mv = MotionVector {
                row: eff_pred.row + 2 * step,
                col: eff_pred.col - 3 * step,
            };
            let est = lut.mvd_bits(mv, pred, coarse_prec, ctx);
            let exact = exact_mvd_rate(&base_cdfs, mv, pred, coarse_prec, ctx);
            let diff = est.0.abs_diff(exact.0);
            assert!(
                diff < 128,
                "frame={frame_prec} coarse={coarse_prec}: est={} exact={} diff={diff}",
                est.0,
                exact.0
            );
        }
        assert_eq!(
            lut.amvd_bits(MotionVector { row: 15, col: -20 }, pred),
            None
        );
        for &d_row in &[0, 2, -4, 6, -8, 16, -32, 64, -128] {
            for &d_col in &[0, -2, 8, 64, -128] {
                let mv = MotionVector {
                    row: pred.row + d_row,
                    col: pred.col + d_col,
                };
                let est = lut.amvd_bits(mv, pred).unwrap();
                let mut cdfs = base_cdfs.clone();
                let mut journal = CdfJournal::new(&cdfs);
                let mut sink = RateSink::adapting();
                let row = cdfs
                    .row_mut(TileCdfSelector::UseAmvd { index: 4, ctx: 0 })
                    .unwrap();
                sink.symbol(row, Symbol::new(1)).unwrap();
                write_mvds(
                    (&mut cdfs, &mut journal),
                    MvdCoding {
                        precision: MV_PRECISION_QUARTER_PEL,
                        use_amvd: true,
                        derive_sign: false,
                        derive_threshold: 1,
                    },
                    &[MotionVector {
                        row: d_row,
                        col: d_col,
                    }],
                    &mut sink,
                )
                .unwrap();
                let diff = est.0.abs_diff(sink.bits.0);
                assert!(
                    diff < 128,
                    "amvd ({d_row},{d_col}): est={} exact={} diff={diff}",
                    est.0,
                    sink.bits.0
                );
            }
        }
        assert!(lut.drl_bits(0, 1, 2).0 < lut.drl_bits(0, 1, 4).0);
        assert_eq!(lut.drl_bits(0, 0, 1).0, 0);
    }
}
