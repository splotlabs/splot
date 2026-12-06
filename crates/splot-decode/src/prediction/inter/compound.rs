// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::symbol::SymbolDecoder;

use super::MotionVector;
use super::find_mv_stack::ref_count_ctx;
use super::mode_symbols::{InterModeSymbols, TileModeSymbols};
use crate::Result;
use crate::bitstream::tile_payload::{
    COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN, COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN, TileCdfSubset,
};

const COMPOUND_MODE_NEAR_NEARMV: u8 = 0;
const COMPOUND_MODE_NEAR_NEWMV: u8 = 1;
const COMPOUND_MODE_NEW_NEARMV: u8 = 2;
const COMPOUND_MODE_SAME_REF_GLOBAL_GLOBALMV: u8 = 2;
const COMPOUND_MODE_NEW_NEWMV: u8 = 4;
const RANKED_REF0_TO_PRUNE: usize = 3;
const MAX_REFS_PER_FRAME: usize = 7;
const _COMPOUND_MODE_MATCH_CDF_ROW_LEN_CHECK: () = {
    assert!(COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN == 5);
    assert!(COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN == 6);
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundParseInput {
    pub num_total_refs: usize,
    pub num_same_ref_compound: u8,
    pub ref_counts: u32,
    pub ref_distance_nonnegative: [bool; MAX_REFS_PER_FRAME],
}

/// A compound `YMode` (§ 5.20.7.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CompoundMode {
    /// `NEAR_NEARMV`: the DRL candidate pair.
    NearNear,
    /// `NEAR_NEWMV`: list 1 codes a difference.
    NearNew,
    /// `NEW_NEARMV`: list 0 codes a difference.
    NewNear,
    /// `GLOBAL_GLOBALMV`: the global motion vectors.
    GlobalGlobal,
    /// `JOINT_NEWMV`: one difference, projected onto the other list.
    JointNew,
    /// `NEW_NEWMV`: both lists code a difference.
    NewNew,
}

impl CompoundMode {
    pub const fn has_newmv(self) -> bool {
        match self {
            Self::NearNear | Self::GlobalGlobal => false,
            Self::NearNew | Self::NewNear | Self::JointNew | Self::NewNew => true,
        }
    }

    pub(crate) const fn has_nearmv(self) -> bool {
        match self {
            Self::NearNear | Self::NearNew | Self::NewNear => true,
            Self::GlobalGlobal | Self::JointNew | Self::NewNew => false,
        }
    }

    pub const fn reads_drl_idx(self) -> bool {
        self.has_newmv() || self.has_nearmv()
    }

    pub const fn has_second_drl(self) -> bool {
        match self {
            Self::NearNear | Self::NearNew => true,
            Self::NewNear | Self::GlobalGlobal | Self::JointNew | Self::NewNew => false,
        }
    }

    pub const fn mvd_sign_derivation_threshold(self) -> usize {
        match self {
            Self::NearNear
            | Self::NearNew
            | Self::NewNear
            | Self::GlobalGlobal
            | Self::JointNew => 1,
            Self::NewNew => 4,
        }
    }

    pub(crate) const fn use_amvd_index(self, use_optflow: bool) -> Option<usize> {
        match (self, use_optflow) {
            (Self::NearNear | Self::GlobalGlobal, _) => None,
            (Self::NearNew, false) => Some(0),
            (Self::NearNew, true) => Some(2),
            (Self::NewNear, false) => Some(1),
            (Self::NewNear, true) => Some(3),
            (Self::JointNew, false) => Some(5),
            (Self::JointNew, true) => Some(6),
            (Self::NewNew, false) => Some(7),
            (Self::NewNew, true) => Some(8),
        }
    }

    pub(crate) const fn list0_is_newmv(self) -> bool {
        match self {
            Self::NearNear | Self::NearNew | Self::GlobalGlobal => false,
            Self::NewNear | Self::JointNew | Self::NewNew => true,
        }
    }

    pub(crate) const fn list1_is_newmv(self) -> bool {
        match self {
            Self::NearNear | Self::NewNear | Self::GlobalGlobal | Self::JointNew => false,
            Self::NearNew | Self::NewNew => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundBlockSyntax {
    pub y_mode: CompoundMode,
    pub use_optflow: bool,
    pub ref_frame0: i8,
    pub ref_frame1: i8,
    pub mv0: MotionVector,
    pub mv1: MotionVector,
}

pub(crate) fn read_compound_reference_pair(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: CompoundParseInput,
) -> Result<(i8, i8)> {
    compound_reference_pair(input, &mut TileModeSymbols { cdfs, symbols })
}

/// § 5.20.7.11 `read_compound_ref`: `symbols` answers each `comp_ref`
/// symbol, so a writer that answers for a target pair codes exactly the
/// symbols the decoder reads.
#[inline]
pub fn compound_reference_pair(
    input: CompoundParseInput,
    symbols: &mut impl InterModeSymbols,
) -> Result<(i8, i8)> {
    if input.num_total_refs > MAX_REFS_PER_FRAME {
        return Err(crate::DecodeHeaderStateError::InvalidInterReferenceMap.into());
    }
    let n_refs = input.num_total_refs;
    let same_ref_compound = usize::from(input.num_same_ref_compound).min(n_refs);
    let mut ref_frames = [n_refs.saturating_sub(1); 2];
    let mut n_bits = 0usize;
    let mut may_have_same_ref_compound = same_ref_compound > 0;
    let mut ref_idx = 0usize;

    while (compound_ref_loop_has_more(ref_idx, n_refs, n_bits) || may_have_same_ref_compound)
        && n_bits < 2
    {
        let implicit_ref0 = n_bits == 0
            && (ref_idx >= RANKED_REF0_TO_PRUNE - 1
                || ref_idx >= n_refs.saturating_sub(2) && ref_idx + 1 >= same_ref_compound);
        let comp_ref = if implicit_ref0 {
            1
        } else if n_bits == 0 {
            symbols.comp_ref0(ref_count_ctx(input.ref_counts, n_refs, ref_idx), ref_idx)
        } else {
            let first_ref = ref_frames[0];
            let bit_type = compound_ref_bit_type(input, first_ref, ref_idx);
            symbols.comp_ref1(
                ref_count_ctx(input.ref_counts, n_refs, ref_idx),
                bit_type,
                ref_idx,
            )
        };

        if comp_ref != 0 {
            ref_frames[n_bits] = ref_idx;
            n_bits += 1;
        }

        if ref_idx < same_ref_compound && may_have_same_ref_compound {
            may_have_same_ref_compound = comp_ref == 0 && ref_idx + 1 < same_ref_compound;
            if comp_ref == 0 {
                ref_idx += 1;
            }
        } else {
            may_have_same_ref_compound = false;
            ref_idx += 1;
        }
    }

    if n_bits < 2 {
        ref_frames[1] = n_refs.saturating_sub(1);
    }
    if n_bits < 1 {
        ref_frames[0] = if same_ref_compound > 0 && n_refs.saturating_sub(1) < same_ref_compound {
            n_refs.saturating_sub(1)
        } else {
            n_refs.saturating_sub(2)
        };
    }

    let ref0 = i8::try_from(ref_frames[0])
        .map_err(|_| crate::DecodeHeaderStateError::InvalidInterReferenceMap)?;
    let ref1 = i8::try_from(ref_frames[1])
        .map_err(|_| crate::DecodeHeaderStateError::InvalidInterReferenceMap)?;
    Ok((ref0, ref1))
}

pub(crate) fn read_compound_mode_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    pair: (i8, i8),
    new_mv_context: usize,
    is_joint_ctx: usize,
) -> CompoundBlockSyntax {
    let y_mode = compound_y_mode(
        pair,
        (new_mv_context, is_joint_ctx),
        &mut TileModeSymbols { cdfs, symbols },
    );
    CompoundBlockSyntax {
        y_mode,
        use_optflow: false,
        ref_frame0: pair.0,
        ref_frame1: pair.1,
        mv0: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
    }
}

/// § 5.20.7.6 compound `YMode` of the reference `pair` with the
/// `(NewMvContext, is_joint)` contexts; `symbols` answers each symbol.
#[inline]
pub fn compound_y_mode(
    pair: (i8, i8),
    (new_mv_context, is_joint_ctx): (usize, usize),
    symbols: &mut impl InterModeSymbols,
) -> CompoundMode {
    if pair.0 == pair.1 {
        same_refs_compound_mode(symbols.compound_mode_same_refs(new_mv_context))
    } else if symbols.is_joint(is_joint_ctx) != 0 {
        CompoundMode::JointNew
    } else {
        non_joint_compound_mode(symbols.compound_mode_non_joint(new_mv_context))
    }
}

/// The `YMode` of `compound_mode` over the same-reference alphabet.
pub const fn same_refs_compound_mode(compound_mode: u8) -> CompoundMode {
    match compound_mode {
        COMPOUND_MODE_NEAR_NEARMV => CompoundMode::NearNear,
        1 => CompoundMode::NearNew,
        COMPOUND_MODE_SAME_REF_GLOBAL_GLOBALMV => CompoundMode::GlobalGlobal,
        // The four-symbol § 5.20.7.6 alphabet leaves only NewNew (3).
        _ => CompoundMode::NewNew,
    }
}

/// The `YMode` of `compound_mode` over the non-joint alphabet.
pub const fn non_joint_compound_mode(compound_mode: u8) -> CompoundMode {
    match compound_mode {
        COMPOUND_MODE_NEAR_NEARMV => CompoundMode::NearNear,
        COMPOUND_MODE_NEAR_NEWMV => CompoundMode::NearNew,
        COMPOUND_MODE_NEW_NEARMV => CompoundMode::NewNear,
        COMPOUND_MODE_NEW_NEWMV => CompoundMode::NewNew,
        // The five-symbol § 5.20.7.6 alphabet leaves only GlobalGlobal (3).
        _ => CompoundMode::GlobalGlobal,
    }
}

fn compound_ref_loop_has_more(ref_idx: usize, n_refs: usize, n_bits: usize) -> bool {
    n_refs
        .checked_add(n_bits)
        .and_then(|limit| limit.checked_sub(2))
        .is_some_and(|limit| ref_idx < limit)
}

fn compound_ref_bit_type(input: CompoundParseInput, first_ref: usize, second_ref: usize) -> usize {
    let first_nonnegative = input.ref_distance_nonnegative[first_ref];
    let second_nonnegative = input.ref_distance_nonnegative[second_ref];
    usize::from(first_nonnegative ^ second_nonnegative)
}

#[cfg(test)]
#[path = "compound_tests.rs"]
mod tests;
