// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 8.3.2 coefficient-symbol CDF context derivation.

use splot_core::coefficient::{COEFF_BASE_RANGE, LF_SIG_COEF_CONTEXTS_2D, SIG_REF_DIFF_OFFSET_NUM};
use splot_core::tables::conversion::SIG_REF_DIFF_OFFSET;

use super::super::coeff_state::{DC_CATEGORY_SHIFT, LEVEL_INDEX_MASK, LevelGrid};

const SIG_COEF_CONTEXTS_EOB: usize = 4;
pub(crate) const LF_SIG_COEF_CONTEXTS_2D_UV: usize = 8;
pub(crate) const SIG_OFFSETS: [[[i32; 2]; SIG_REF_DIFF_OFFSET_NUM]; 3] = SIG_REF_DIFF_OFFSET;
pub(crate) const MAX_BASE_BR_RANGE: u32 = 6;
pub(crate) const CHROMA_2D_PLANE_CONTEXT_OFFSET: [usize; 3] = [4, 0, 4];
pub(crate) const LF_2D_CONTEXT_CAP_AND_OFFSET: [(usize, usize); 3] = [(8, 0), (6, 9), (4, 16)];
pub(crate) const HF_2D_CONTEXT_OFFSET: [usize; 3] = [0, 5, 10];
const DC_POSITIVE: u64 = 0x0202_0202_0202_0202 << DC_CATEGORY_SHIFT;
const DC_NEGATIVE: u64 = 0x0101_0101_0101_0101 << DC_CATEGORY_SHIFT;

crate_getters! {
    /// Neighbour offsets `[row, col]` for `coeff_base` and `coeff_br` contexts of `tx_class`.
    pub fn context_offsets(tx_class: usize) -> [[usize; 2]; SIG_REF_DIFF_OFFSET_NUM] => SIG_OFFSETS[tx_class_idx(tx_class)].map(|[r, c]| [r as usize, c as usize]);
    const fn tx_class_idx(tx_class: usize) -> usize => if tx_class < 3 { tx_class } else { 0 };
    fn clamped_level_at(level: &[u8], stride: usize, row: usize, col: usize, limit: u32) -> u32 => level.get(row.wrapping_mul(stride).wrapping_add(col)).map_or(0, |&v| u32::from(v).min(limit));
    fn level_near(level: &LevelGrid, base: usize, stride: usize, dr: usize, dc: usize, limit: u32) -> u32 => u32::from(level[(base & LEVEL_INDEX_MASK) + (dr.wrapping_mul(stride).wrapping_add(dc) & LEVEL_INDEX_MASK)]).min(limit);
    pub const fn coeff_base_eob_ctx(c: usize, bwl: u32, height: usize) -> usize {
        let num = match height.checked_shl(bwl) { Some(v) => v, None => usize::MAX };
        if c == 0 { SIG_COEF_CONTEXTS_EOB - 4 } else if c <= num / 8 { SIG_COEF_CONTEXTS_EOB - 3 } else if c <= num / 4 { SIG_COEF_CONTEXTS_EOB - 2 } else { SIG_COEF_CONTEXTS_EOB - 1 }
    }
    pub const fn coeff_base_bob_ctx(bob: usize, seg_eob: usize) -> usize => if bob <= seg_eob >> 3 { 0 } else if bob <= seg_eob >> 2 { 1 } else { 2 };
    fn idtx_neighbour_mag(level: &[u8], row: usize, col: usize, stride: usize, clamp: u32) -> u32 => (if col > 0 { clamped_level_at(level, stride, row, col - 1, clamp) } else { 0 }) + if row > 0 { clamped_level_at(level, stride, row - 1, col, clamp) } else { 0 };
    pub fn coeff_base_idtx_ctx(level: &[u8], row: usize, col: usize, stride: usize) -> usize => idtx_neighbour_mag(level, row, col, stride, 3) as usize;
    pub fn coeff_br_idtx_ctx(level: &[u8], row: usize, col: usize, stride: usize) -> usize => idtx_neighbour_mag(level, row, col, stride, MAX_BASE_BR_RANGE - 1).min(6) as usize;
    const fn dc_votes(word: u64) -> i32 => (word & DC_POSITIVE).count_ones() as i32 - (word & DC_NEGATIVE).count_ones() as i32;
    const fn qsign_at(qs: &[i8], row: usize, col: usize, stride: usize) -> i32 {
        let idx = row.saturating_mul(stride).saturating_add(col);
        if idx < qs.len() { qs[idx] as i32 } else { 0 }
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffBrContext {
        pub row: usize, pub col: usize, pub stride: usize,
        pub plane: usize, pub is_lf: bool, pub tx_class: usize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffBaseContext {
        pub row: usize, pub col: usize, pub stride: usize, pub plane: usize,
        pub is_lf: bool, pub is_hidden: bool, pub c: usize, pub tx_class: usize,
    }
}
pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CoeffBaseSelection {
        Ph { ctx: usize }, LfUv { ctx: usize }, Uv { ctx: usize }, Lf { ctx: usize }, Hf { ctx: usize },
    }
}

impl CoeffBrContext {
    #[expect(
        clippy::inline_always,
        reason = "measured: plain inline leaves two out-of-line calls in the level loop"
    )]
    #[inline(always)]
    pub fn ctx(self, level: &LevelGrid) -> usize {
        let (is_dc, class_idx) = (self.row == 0 && self.col == 0, tx_class_idx(self.tx_class));
        let mag = match class_idx {
            1 => self.neighbour_mag::<1>(level),
            2 => self.neighbour_mag::<2>(level),
            _ => self.neighbour_mag::<0>(level),
        };
        let mag = ((mag + 1) >> 1).min(MAX_BASE_BR_RANGE) as usize;
        if self.plane > 0 {
            mag.min(3)
        } else if (is_dc && class_idx != 0) || (!is_dc && self.is_lf) {
            mag + 7
        } else {
            mag
        }
    }
    #[expect(clippy::inline_always, reason = "measured: per-coefficient context")]
    #[inline(always)]
    fn neighbour_mag<const CLASS: usize>(self, level: &LevelGrid) -> u32 {
        let base = self.row.wrapping_mul(self.stride).wrapping_add(self.col);
        let at = |[dr, dc]: [i32; 2]| {
            level_near(
                level,
                base,
                self.stride,
                dr as usize,
                dc as usize,
                MAX_BASE_BR_RANGE - 1,
            )
        };
        let off = SIG_OFFSETS[CLASS];
        let mag = at(off[0]) + at(off[1]);
        if CLASS != 0 && self.plane > 0 {
            mag
        } else {
            mag + at(off[2])
        }
    }
}

impl CoeffBaseContext {
    #[expect(
        clippy::inline_always,
        reason = "the coefficient loop calls this per coefficient; keep it inlined beside the encoder facade"
    )]
    #[inline(always)]
    pub fn select(&self, level: &LevelGrid) -> CoeffBaseSelection {
        let class_idx = tx_class_idx(self.tx_class);
        let mag = match class_idx {
            1 => self.neighbour_mag::<1>(level),
            2 => self.neighbour_mag::<2>(level),
            _ => self.neighbour_mag::<0>(level),
        };
        let ctx = ((mag + 1) >> 1) as usize;
        if self.is_hidden && self.c == 0 {
            return CoeffBaseSelection::Ph { ctx: ctx.min(4) };
        }
        if self.plane > 0 {
            let ctx2 = ctx.min(3);
            let uv_ctx = if class_idx != 0 {
                ctx2 + LF_SIG_COEF_CONTEXTS_2D_UV
            } else {
                ctx2 + CHROMA_2D_PLANE_CONTEXT_OFFSET[self.plane.min(2)]
            };
            return if self.is_lf {
                CoeffBaseSelection::LfUv { ctx: uv_ctx }
            } else {
                CoeffBaseSelection::Uv { ctx: uv_ctx }
            };
        }
        if self.is_lf {
            let lf_ctx = if class_idx == 0 {
                let bucket = if self.c == 0 {
                    0
                } else if self.row + self.col < 2 {
                    1
                } else {
                    2
                };
                let (cap, offset) = LF_2D_CONTEXT_CAP_AND_OFFSET[bucket];
                ctx.min(cap) + offset
            } else if [self.row, self.col, self.row][class_idx] == 0 {
                LF_SIG_COEF_CONTEXTS_2D + ctx.min(6)
            } else {
                LF_SIG_COEF_CONTEXTS_2D + 7 + ctx.min(4)
            };
            return CoeffBaseSelection::Lf { ctx: lf_ctx };
        }
        let ctx2 = ctx.min(4);
        let hf_ctx = if class_idx == 0 {
            let diag = self.row + self.col;
            ctx2 + HF_2D_CONTEXT_OFFSET[usize::from(diag >= 6) + usize::from(diag >= 8)]
        } else {
            ctx2 + 15
        };
        CoeffBaseSelection::Hf { ctx: hf_ctx }
    }
    #[expect(clippy::inline_always, reason = "measured: per-coefficient context")]
    #[inline(always)]
    fn neighbour_mag<const CLASS: usize>(&self, level: &LevelGrid) -> u32 {
        let lf_limit = self.is_lf && !(self.is_hidden && self.c == 0);
        let near_limit = if lf_limit { 5 } else { 3 };
        let far_limit = if lf_limit && CLASS == 0 { 5 } else { 3 };
        let base = self.row.wrapping_mul(self.stride).wrapping_add(self.col);
        let at = |[dr, dc]: [i32; 2], limit| {
            level_near(level, base, self.stride, dr as usize, dc as usize, limit)
        };
        let off = SIG_OFFSETS[CLASS];
        let mag = at(off[0], near_limit) + at(off[1], near_limit);
        if self.plane == 0 {
            mag + at(off[2], far_limit) + at(off[3], far_limit) + at(off[4], far_limit)
        } else if CLASS == 0 {
            mag + at(off[2], far_limit)
        } else {
            mag
        }
    }
}

/// The `dc_sign` context (§ 8.3.2) from above and left context lines.
#[expect(clippy::inline_always, reason = "measured: once per coded DC")]
#[inline(always)]
pub(crate) fn dc_sign_ctx(
    above: &[u8],
    left: &[u8],
    x4: usize,
    y4: usize,
    w4: usize,
    h4: usize,
) -> usize {
    match (dc_sign_votes(above, x4, w4) + dc_sign_votes(left, y4, h4)).cmp(&0) {
        core::cmp::Ordering::Less => 1,
        core::cmp::Ordering::Greater => 2,
        core::cmp::Ordering::Equal => 0,
    }
}

#[expect(clippy::inline_always, reason = "measured: twice per coded DC")]
#[inline(always)]
fn dc_sign_votes(line: &[u8], start: usize, len: usize) -> i32 {
    let run = line.get(start..).unwrap_or_default();
    let len = len.min(run.len());
    if (1..=8).contains(&len)
        && let Some(bytes) = run.first_chunk::<8>()
    {
        return dc_votes(u64::from_le_bytes(*bytes) & (u64::MAX >> (64 - 8 * len)));
    }
    run.iter().take(len).map(|&b| dc_votes(u64::from(b))).sum()
}

#[inline]
pub const fn idtx_sign_ctx(
    quant_sign: &[i8],
    level: &[u8],
    row: usize,
    col: usize,
    stride: usize,
) -> usize {
    let signc = (if col > 0 {
        qsign_at(quant_sign, row, col - 1, stride)
    } else {
        0
    }) + (if row > 0 {
        qsign_at(quant_sign, row - 1, col, stride)
    } else {
        0
    }) + if col > 0 && row > 0 {
        qsign_at(quant_sign, row - 1, col - 1, stride)
    } else {
        0
    };
    let mut ctx: usize = if signc > 2 {
        5
    } else if signc < -2 {
        6
    } else if signc > 0 {
        1
    } else if signc < 0 {
        2
    } else {
        0
    };
    let lidx = row.saturating_mul(stride).saturating_add(col);
    if lidx < level.len() && level[lidx] > COEFF_BASE_RANGE as u8 && ctx != 0 {
        ctx += 2;
    }
    ctx
}

#[cfg(test)]
#[path = "coeff_context_tests.rs"]
mod tests;
