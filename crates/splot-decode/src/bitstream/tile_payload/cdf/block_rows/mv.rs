// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SHELL-coded motion-vector CDF rows for AV2 § 5.20.7.20.

use splot_core::symbol::SymbolDecoder;
use splot_core::tables::cdf::{
    DEFAULT_AMVD_INDICES_CDF, DEFAULT_COL_MV_GREATER_CDF, DEFAULT_COL_MV_INDEX_CDF,
    DEFAULT_JOINT_SHELL_LAST_TWO_CLASSES_CDF, DEFAULT_JOINT_SHELL_SET_CDF,
    DEFAULT_JOINT_SHELL0_CLASS0_CDF, DEFAULT_JOINT_SHELL0_CLASS1_CDF,
    DEFAULT_JOINT_SHELL1_CLASS0_CDF, DEFAULT_JOINT_SHELL1_CLASS1_CDF,
    DEFAULT_JOINT_SHELL3_CLASS0_CDF, DEFAULT_JOINT_SHELL3_CLASS1_CDF,
    DEFAULT_JOINT_SHELL4_CLASS0_CDF, DEFAULT_JOINT_SHELL4_CLASS1_CDF,
    DEFAULT_JOINT_SHELL5_CLASS0_CDF, DEFAULT_JOINT_SHELL5_CLASS1_CDF,
    DEFAULT_JOINT_SHELL6_CLASS0_CDF, DEFAULT_JOINT_SHELL6_CLASS1_CDF,
    DEFAULT_MV_JOINT_ADAPTIVE_CDF, DEFAULT_SHELL_OFFSET_CLASS2_CDF,
    DEFAULT_SHELL_OFFSET_LOW_CLASS_CDF, DEFAULT_SHELL_OFFSET_OTHER_CLASS_CDF,
};

use super::super::block_read::{read_row, row_at};
#[cfg(any(debug_assertions, fuzzing, test))]
use super::super::cdf_store_valid;
use super::super::util::checked_context;
use super::super::{
    CDF_ROW_LEN, CdfSelectorAxis, TileCdfArray, TileCdfError, avg_cdf_store, blend_cdf_store,
    scale_cdf_store,
};

const MV_CONTEXTS: usize = 2;
const SHELL_OFFSET_LOW_CLASS_BANKS: usize = 2;
const COL_MV_GREATER_BANKS: usize = 2;
const COL_MV_INDEX_BANKS: usize = 4;
const SHELL_OFFSET_OTHER_CLASS_BANKS: usize = 16;

pub_enums! {
    /// A § 5.20.7.20 `read_mv` CDF row.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum MvCdfSelector {
        JointShellSet { mv_ctx: usize },
        JointShellClass { precision: usize, shell_set: usize, mv_ctx: usize },
        JointShellLastTwo { mv_ctx: usize },
        ShellOffsetLowClass { mv_ctx: usize, shell_class: usize },
        ShellOffsetClass2 { mv_ctx: usize },
        ShellOffsetOtherClass { mv_ctx: usize, i: usize },
        ColMvGreater { mv_ctx: usize, i: usize },
        ColMvIndex { mv_ctx: usize, ctx: usize },
        AmvdJoint,
        AmvdIndex { comp: usize },
    }
}

cdf_rows! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct MvCdfRows[MvCdfElement]() {
        joint_shell_set[MV_CONTEXTS]: CDF_ROW_LEN = [DEFAULT_JOINT_SHELL_SET_CDF; MV_CONTEXTS],
        joint_shell0_class0[MV_CONTEXTS]: 6 = [DEFAULT_JOINT_SHELL0_CLASS0_CDF; MV_CONTEXTS],
        joint_shell0_class1[MV_CONTEXTS]: 7 = [DEFAULT_JOINT_SHELL0_CLASS1_CDF; MV_CONTEXTS],
        joint_shell1_class0[MV_CONTEXTS]: 7 = [DEFAULT_JOINT_SHELL1_CLASS0_CDF; MV_CONTEXTS],
        joint_shell1_class1[MV_CONTEXTS]: 7 = [DEFAULT_JOINT_SHELL1_CLASS1_CDF; MV_CONTEXTS],
        joint_shell3_class0[MV_CONTEXTS]: 8 = [DEFAULT_JOINT_SHELL3_CLASS0_CDF; MV_CONTEXTS],
        joint_shell3_class1[MV_CONTEXTS]: 8 = [DEFAULT_JOINT_SHELL3_CLASS1_CDF; MV_CONTEXTS],
        joint_shell4_class0[MV_CONTEXTS]: 8 = [DEFAULT_JOINT_SHELL4_CLASS0_CDF; MV_CONTEXTS],
        joint_shell4_class1[MV_CONTEXTS]: 9 = [DEFAULT_JOINT_SHELL4_CLASS1_CDF; MV_CONTEXTS],
        joint_shell5_class0[MV_CONTEXTS]: 9 = [DEFAULT_JOINT_SHELL5_CLASS0_CDF; MV_CONTEXTS],
        joint_shell5_class1[MV_CONTEXTS]: 9 = [DEFAULT_JOINT_SHELL5_CLASS1_CDF; MV_CONTEXTS],
        joint_shell6_class0[MV_CONTEXTS]: 9 = [DEFAULT_JOINT_SHELL6_CLASS0_CDF; MV_CONTEXTS],
        joint_shell6_class1[MV_CONTEXTS]: 9 = [DEFAULT_JOINT_SHELL6_CLASS1_CDF; MV_CONTEXTS],
        joint_shell_last_two[MV_CONTEXTS]: CDF_ROW_LEN = [DEFAULT_JOINT_SHELL_LAST_TWO_CLASSES_CDF; MV_CONTEXTS],
        shell_offset_low_class[MV_CONTEXTS][SHELL_OFFSET_LOW_CLASS_BANKS]: CDF_ROW_LEN = [DEFAULT_SHELL_OFFSET_LOW_CLASS_CDF; MV_CONTEXTS],
        shell_offset_class2[MV_CONTEXTS]: CDF_ROW_LEN = [DEFAULT_SHELL_OFFSET_CLASS2_CDF; MV_CONTEXTS],
        shell_offset_other_class[MV_CONTEXTS][SHELL_OFFSET_OTHER_CLASS_BANKS]: CDF_ROW_LEN = [DEFAULT_SHELL_OFFSET_OTHER_CLASS_CDF; MV_CONTEXTS],
        col_mv_greater[MV_CONTEXTS][COL_MV_GREATER_BANKS]: CDF_ROW_LEN = [DEFAULT_COL_MV_GREATER_CDF; MV_CONTEXTS],
        col_mv_index[MV_CONTEXTS][COL_MV_INDEX_BANKS]: CDF_ROW_LEN = [DEFAULT_COL_MV_INDEX_CDF; MV_CONTEXTS],
        amvd_joint[1]: 5 = [DEFAULT_MV_JOINT_ADAPTIVE_CDF],
        amvd_index[2]: 9 = DEFAULT_AMVD_INDICES_CDF,
        ..
    }
}

macro_rules! shell_class_match {
    ($s:ident, $p:expr, $set:expr, $s1:pat, |$t:ident| $b:expr, $m:expr) => {
        match ($p, $set) {
            (0, 0) => {
                let $t = $s.joint_shell0_class0();
                $b
            }
            (0, $s1) => {
                let $t = $s.joint_shell0_class1();
                $b
            }
            (1, 0) => {
                let $t = $s.joint_shell1_class0();
                $b
            }
            (1, $s1) => {
                let $t = $s.joint_shell1_class1();
                $b
            }
            (3, 0) => {
                let $t = $s.joint_shell3_class0();
                $b
            }
            (3, $s1) => {
                let $t = $s.joint_shell3_class1();
                $b
            }
            (4, 0) => {
                let $t = $s.joint_shell4_class0();
                $b
            }
            (4, $s1) => {
                let $t = $s.joint_shell4_class1();
                $b
            }
            (5, 0) => {
                let $t = $s.joint_shell5_class0();
                $b
            }
            (5, $s1) => {
                let $t = $s.joint_shell5_class1();
                $b
            }
            (6, 0) => {
                let $t = $s.joint_shell6_class0();
                $b
            }
            (6, $s1) => {
                let $t = $s.joint_shell6_class1();
                $b
            }
            _ => $m,
        }
    };
}

impl MvCdfRows {
    #[inline(always)]
    pub(crate) fn row_mut(&mut self, selector: MvCdfSelector) -> Result<&mut [u16], TileCdfError> {
        use {CdfSelectorAxis as X, MvCdfSelector as S, TileCdfArray as A};
        match selector {
            S::JointShellSet { mv_ctx } => checked_1d(
                self.joint_shell_set(),
                mv_ctx,
                X::MvCtx,
                A::JointShell6Class,
            ),
            S::JointShellClass {
                precision,
                shell_set,
                mv_ctx,
            } => self.joint_shell_class_row_mut(precision, shell_set, mv_ctx),
            S::JointShellLastTwo { mv_ctx } => checked_1d(
                self.joint_shell_last_two(),
                mv_ctx,
                X::MvCtx,
                A::JointShell6Class,
            ),
            S::ShellOffsetLowClass {
                mv_ctx,
                shell_class,
            } => checked_2d(
                self.shell_offset_low_class(),
                (mv_ctx, X::MvCtx),
                (shell_class, X::ShellClass),
                A::ShellOffsetLowClass,
            ),
            S::ShellOffsetClass2 { mv_ctx } => checked_1d(
                self.shell_offset_class2(),
                mv_ctx,
                X::MvCtx,
                A::ShellOffsetLowClass,
            ),
            S::ShellOffsetOtherClass { mv_ctx, i } => checked_2d(
                self.shell_offset_other_class(),
                (mv_ctx, X::MvCtx),
                (i, X::I),
                A::ShellOffsetOtherClass,
            ),
            S::ColMvGreater { mv_ctx, i } => checked_2d(
                self.col_mv_greater(),
                (mv_ctx, X::MvCtx),
                (i, X::I),
                A::ColMvGreater,
            ),
            S::ColMvIndex { mv_ctx, ctx } => checked_2d(
                self.col_mv_index(),
                (mv_ctx, X::MvCtx),
                (ctx, X::Ctx),
                A::ColMvIndex,
            ),
            S::AmvdJoint => Ok(self.amvd_joint()[0].as_mut_slice()),
            S::AmvdIndex { comp } => checked_1d(self.amvd_index(), comp, X::Comp, A::AmvdIndex),
        }
    }

    #[inline(always)]
    pub(crate) fn read(
        &mut self,
        sym: &mut SymbolDecoder<'_>,
        selector: MvCdfSelector,
    ) -> Option<u8> {
        use MvCdfSelector as S;
        let out = match selector {
            S::JointShellSet { mv_ctx } => read_row(sym, row_at(self.joint_shell_set(), mv_ctx)),
            S::JointShellClass {
                precision,
                shell_set,
                mv_ctx,
            } => shell_class_match!(
                self,
                precision,
                shell_set,
                _,
                |t| read_row(sym, row_at(t, mv_ctx)),
                return None
            ),
            S::JointShellLastTwo { mv_ctx } => {
                read_row(sym, row_at(self.joint_shell_last_two(), mv_ctx))
            }
            S::ShellOffsetLowClass {
                mv_ctx,
                shell_class,
            } => read_row(
                sym,
                row_at(row_at(self.shell_offset_low_class(), mv_ctx), shell_class),
            ),
            S::ShellOffsetClass2 { mv_ctx } => {
                read_row(sym, row_at(self.shell_offset_class2(), mv_ctx))
            }
            S::ShellOffsetOtherClass { mv_ctx, i } => read_row(
                sym,
                row_at(row_at(self.shell_offset_other_class(), mv_ctx), i),
            ),
            S::ColMvGreater { mv_ctx, i } => {
                read_row(sym, row_at(row_at(self.col_mv_greater(), mv_ctx), i))
            }
            S::ColMvIndex { mv_ctx, ctx } => {
                read_row(sym, row_at(row_at(self.col_mv_index(), mv_ctx), ctx))
            }
            S::AmvdJoint => read_row(sym, &mut self.amvd_joint()[0]),
            S::AmvdIndex { comp } => read_row(sym, row_at(self.amvd_index(), comp)),
        };
        Some(out as u8)
    }

    crate_getters! {
        pub(crate) fn average_from_tile(&mut self, tile: &Self, tile_num: u32, num_log2: u8) => avg_cdf_store(&mut self.store, &tile.store, &Self::BOUNDS, tile_num, num_log2);
        pub(crate) fn blend(&mut self, primary: &Self, saved: &Self) => blend_cdf_store(&mut self.store, &primary.store, &saved.store, &Self::STATE);
        #[cfg(any(debug_assertions, fuzzing, test))]
        pub(crate) fn rows_valid(&self) -> bool => cdf_store_valid(&self.store, &Self::BOUNDS);
        pub(crate) fn scale_counts(&mut self) => scale_cdf_store(&mut self.store, &Self::STATE);
    }

    fn joint_shell_class_row_mut(
        &mut self,
        prec: usize,
        set: usize,
        mv_ctx: usize,
    ) -> Result<&mut [u16], TileCdfError> {
        checked_context(
            TileCdfArray::JointShell6Class,
            CdfSelectorAxis::ShellSet,
            set,
            2,
        )?;
        checked_context(
            TileCdfArray::JointShell6Class,
            CdfSelectorAxis::MvCtx,
            mv_ctx,
            MV_CONTEXTS,
        )?;
        shell_class_match!(
            self,
            prec,
            set,
            1,
            |t| Ok(t[mv_ctx].as_mut_slice()),
            Err(TileCdfError::selector_out_of_range(
                TileCdfArray::JointShell6Class,
                CdfSelectorAxis::Precision,
                prec,
                7
            ))
        )
    }
}

fn checked_1d<const R: usize, const N: usize>(
    rows: &mut [[u16; R]; N],
    idx: usize,
    axis: CdfSelectorAxis,
    arr: TileCdfArray,
) -> Result<&mut [u16], TileCdfError> {
    rows.get_mut(idx)
        .map(<[u16; R]>::as_mut_slice)
        .ok_or_else(|| TileCdfError::selector_out_of_range(arr, axis, idx, N))
}

fn checked_2d<const R: usize, const O: usize, const I: usize>(
    rows: &mut [[[u16; R]; I]; O],
    (outer, o_axis): (usize, CdfSelectorAxis),
    (inner, i_axis): (usize, CdfSelectorAxis),
    arr: TileCdfArray,
) -> Result<&mut [u16], TileCdfError> {
    let bank = rows
        .get_mut(outer)
        .ok_or_else(|| TileCdfError::selector_out_of_range(arr, o_axis, outer, O))?;
    checked_1d(bank, inner, i_axis, arr)
}
