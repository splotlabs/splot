// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SHELL-coded motion-vector CDF rows for AV2 § 5.20.7.20.

use splot_core::symbol::SymbolDecoder;
use splot_core::tables::cdf as d;

use super::super::block_read::{read_row, row_at};
use super::super::util::checked_context;
use super::super::{CDF_ROW_LEN, CdfSelectorAxis, TileCdfArray, TileCdfError};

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
        joint_shell_set[MV_CONTEXTS]: CDF_ROW_LEN = [d::DEFAULT_JOINT_SHELL_SET_CDF; MV_CONTEXTS],
        joint_shell0_class0[MV_CONTEXTS]: 6 = [d::DEFAULT_JOINT_SHELL0_CLASS0_CDF; MV_CONTEXTS],
        joint_shell0_class1[MV_CONTEXTS]: 7 = [d::DEFAULT_JOINT_SHELL0_CLASS1_CDF; MV_CONTEXTS],
        joint_shell1_class0[MV_CONTEXTS]: 7 = [d::DEFAULT_JOINT_SHELL1_CLASS0_CDF; MV_CONTEXTS],
        joint_shell1_class1[MV_CONTEXTS]: 7 = [d::DEFAULT_JOINT_SHELL1_CLASS1_CDF; MV_CONTEXTS],
        joint_shell3_class0[MV_CONTEXTS]: 8 = [d::DEFAULT_JOINT_SHELL3_CLASS0_CDF; MV_CONTEXTS],
        joint_shell3_class1[MV_CONTEXTS]: 8 = [d::DEFAULT_JOINT_SHELL3_CLASS1_CDF; MV_CONTEXTS],
        joint_shell4_class0[MV_CONTEXTS]: 8 = [d::DEFAULT_JOINT_SHELL4_CLASS0_CDF; MV_CONTEXTS],
        joint_shell4_class1[MV_CONTEXTS]: 9 = [d::DEFAULT_JOINT_SHELL4_CLASS1_CDF; MV_CONTEXTS],
        joint_shell5_class0[MV_CONTEXTS]: 9 = [d::DEFAULT_JOINT_SHELL5_CLASS0_CDF; MV_CONTEXTS],
        joint_shell5_class1[MV_CONTEXTS]: 9 = [d::DEFAULT_JOINT_SHELL5_CLASS1_CDF; MV_CONTEXTS],
        joint_shell6_class0[MV_CONTEXTS]: 9 = [d::DEFAULT_JOINT_SHELL6_CLASS0_CDF; MV_CONTEXTS],
        joint_shell6_class1[MV_CONTEXTS]: 9 = [d::DEFAULT_JOINT_SHELL6_CLASS1_CDF; MV_CONTEXTS],
        joint_shell_last_two[MV_CONTEXTS]: CDF_ROW_LEN = [d::DEFAULT_JOINT_SHELL_LAST_TWO_CLASSES_CDF; MV_CONTEXTS],
        shell_offset_low_class[MV_CONTEXTS][SHELL_OFFSET_LOW_CLASS_BANKS]: CDF_ROW_LEN = [d::DEFAULT_SHELL_OFFSET_LOW_CLASS_CDF; MV_CONTEXTS],
        shell_offset_class2[MV_CONTEXTS]: CDF_ROW_LEN = [d::DEFAULT_SHELL_OFFSET_CLASS2_CDF; MV_CONTEXTS],
        shell_offset_other_class[MV_CONTEXTS][SHELL_OFFSET_OTHER_CLASS_BANKS]: CDF_ROW_LEN = [d::DEFAULT_SHELL_OFFSET_OTHER_CLASS_CDF; MV_CONTEXTS],
        col_mv_greater[MV_CONTEXTS][COL_MV_GREATER_BANKS]: CDF_ROW_LEN = [d::DEFAULT_COL_MV_GREATER_CDF; MV_CONTEXTS],
        col_mv_index[MV_CONTEXTS][COL_MV_INDEX_BANKS]: CDF_ROW_LEN = [d::DEFAULT_COL_MV_INDEX_CDF; MV_CONTEXTS],
        amvd_joint[1]: 5 = [d::DEFAULT_MV_JOINT_ADAPTIVE_CDF],
        amvd_index[2]: 9 = d::DEFAULT_AMVD_INDICES_CDF,
        ..
    }
}

macro_rules! shell_class_match {
    ($s:ident, $p:expr, $set:expr, $s1:pat, |$t:ident| $b:expr, $m:expr) => {{
        macro_rules! arm {
            ($f:ident) => {{
                let $t = $s.$f();
                $b
            }};
        }
        match ($p, $set) {
            (0, 0) => arm!(joint_shell0_class0),
            (0, $s1) => arm!(joint_shell0_class1),
            (1, 0) => arm!(joint_shell1_class0),
            (1, $s1) => arm!(joint_shell1_class1),
            (3, 0) => arm!(joint_shell3_class0),
            (3, $s1) => arm!(joint_shell3_class1),
            (4, 0) => arm!(joint_shell4_class0),
            (4, $s1) => arm!(joint_shell4_class1),
            (5, 0) => arm!(joint_shell5_class0),
            (5, $s1) => arm!(joint_shell5_class1),
            (6, 0) => arm!(joint_shell6_class0),
            (6, $s1) => arm!(joint_shell6_class1),
            _ => $m,
        }
    }};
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
    pub(crate) fn read(&mut self, sym: &mut SymbolDecoder<'_>, sel: MvCdfSelector) -> Option<u8> {
        use MvCdfSelector as S;
        macro_rules! r1 {
            ($m:ident, $a:expr) => {
                read_row(sym, row_at(self.$m(), $a))
            };
        }
        macro_rules! r2 {
            ($m:ident, $a:expr, $b:expr) => {
                read_row(sym, row_at(row_at(self.$m(), $a), $b))
            };
        }
        let out = match sel {
            S::JointShellSet { mv_ctx: c } => r1!(joint_shell_set, c),
            S::JointShellClass {
                precision: p,
                shell_set: s,
                mv_ctx: c,
            } => {
                shell_class_match!(self, p, s, _, |t| read_row(sym, row_at(t, c)), return None)
            }
            S::JointShellLastTwo { mv_ctx: c } => r1!(joint_shell_last_two, c),
            S::ShellOffsetLowClass {
                mv_ctx: c,
                shell_class: s,
            } => r2!(shell_offset_low_class, c, s),
            S::ShellOffsetClass2 { mv_ctx: c } => r1!(shell_offset_class2, c),
            S::ShellOffsetOtherClass { mv_ctx: c, i } => r2!(shell_offset_other_class, c, i),
            S::ColMvGreater { mv_ctx: c, i } => r2!(col_mv_greater, c, i),
            S::ColMvIndex { mv_ctx: c, ctx } => r2!(col_mv_index, c, ctx),
            S::AmvdJoint => read_row(sym, &mut self.amvd_joint()[0]),
            S::AmvdIndex { comp } => r1!(amvd_index, comp),
        };
        Some(out as u8)
    }

    fn joint_shell_class_row_mut(
        &mut self,
        prec: usize,
        set: usize,
        mv_ctx: usize,
    ) -> Result<&mut [u16], TileCdfError> {
        use {CdfSelectorAxis as X, TileCdfArray::JointShell6Class as A};
        checked_context(A, X::ShellSet, set, 2)?;
        checked_context(A, X::MvCtx, mv_ctx, MV_CONTEXTS)?;
        shell_class_match!(
            self,
            prec,
            set,
            1,
            |t| Ok(t[mv_ctx].as_mut_slice()),
            Err(TileCdfError::selector_out_of_range(
                A,
                X::Precision,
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
    Ok(rows[checked_context(arr, axis, idx, N)?].as_mut_slice())
}

fn checked_2d<const R: usize, const O: usize, const I: usize>(
    rows: &mut [[[u16; R]; I]; O],
    (outer, o_axis): (usize, CdfSelectorAxis),
    (inner, i_axis): (usize, CdfSelectorAxis),
    arr: TileCdfArray,
) -> Result<&mut [u16], TileCdfError> {
    checked_1d(
        &mut rows[checked_context(arr, o_axis, outer, O)?],
        inner,
        i_axis,
        arr,
    )
}
