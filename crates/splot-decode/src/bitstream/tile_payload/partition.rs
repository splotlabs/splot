// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.2 partition decision boundary.

use splot_core::Error as CoreError;
use splot_core::symbol::SymbolDecoder;

use super::cdf::context::{PartitionContextInput, RectPartitionType, SquareSplitContextInput};
use super::cdf::partition_read::PartitionEntrySymbolReadError;
use super::cdf::{TileCdfError, TileCdfSelector, TileCdfSubset};
use super::partition_allowed::PartitionDecisionFacts;

const EXT_PARTITION_TYPES: usize = 10;

pub_enums! {
    /// § 5.20.3.2 partition type.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum PartitionType {
        None = 0, Horz = 1, Vert = 2, Horz3 = 3, Vert3 = 4,
        Horz4A = 5, Horz4B = 6, Vert4A = 7, Vert4B = 8, Split = 9,
    }
}
error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum PartitionDecisionError {
        #[error("partition decision has no allowed partitions")] EmptyAllowedSet,
        #[error("partition decision CDF selection failed: {0}")] Cdf(#[from] TileCdfError),
        #[error("partition decision symbol read failed: {0}")] Symbol(#[from] PartitionEntrySymbolReadError),
        #[error("partition decision literal read failed: {0}")] Literal(#[source] CoreError),
        #[error("partition decision selected disallowed partition {partition:?}")] FinalPartitionDisallowed { partition: PartitionType },
    }
}
pub_structs! {
    /// A set of partition types, bit `PartitionType::index` per member.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct AllowedPartitions { bits: u16 }
    /// Inputs for [`read_partition_decision`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ReadPartitionDecisionInput {
        pub(super) facts: PartitionDecisionFacts,
        pub(super) partition_context: PartitionContextInput,
        pub(super) square_split_context: SquareSplitContextInput,
    }
}

impl PartitionType {
    #[rustfmt::skip]
    pub(crate) const ALL: [Self; EXT_PARTITION_TYPES] = [
        Self::None, Self::Horz, Self::Vert, Self::Horz3, Self::Vert3,
        Self::Horz4A, Self::Horz4B, Self::Vert4A, Self::Vert4B, Self::Split,
    ];
    crate_getters! { pub(crate) const fn index(self) -> usize => self as usize; }
}

impl AllowedPartitions {
    crate_getters! {
        #[must_use] pub(crate) fn new(flags: [bool; EXT_PARTITION_TYPES]) -> Self => Self::from_bits(flags.iter().enumerate().fold(0, |b, (i, &ok)| b | u16::from(ok) << i));
        pub(crate) const fn from_bits(bits: u16) -> Self => Self { bits: bits & ((1 << EXT_PARTITION_TYPES) - 1) };
        pub(crate) const fn bits(self) -> u16 => self.bits;
        pub const fn contains(self, partition: PartitionType) -> bool => self.bits >> partition.index() & 1 != 0;
        pub(crate) const fn count(self) -> usize => self.bits.count_ones() as usize;
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct RectPartitionFamily {
        non_ext: PartitionType, three_way: PartitionType,
        four_way_a: PartitionType, four_way_b: PartitionType,
    }
}
impl RectPartitionFamily {
    const HORZ: Self = Self {
        non_ext: PartitionType::Horz,
        three_way: PartitionType::Horz3,
        four_way_a: PartitionType::Horz4A,
        four_way_b: PartitionType::Horz4B,
    };
    const VERT: Self = Self {
        non_ext: PartitionType::Vert,
        three_way: PartitionType::Vert3,
        four_way_a: PartitionType::Vert4A,
        four_way_b: PartitionType::Vert4B,
    };
    crate_getters! {
        const fn for_rect_type(rt: RectPartitionType) -> Self => match rt { RectPartitionType::Horz => Self::HORZ, RectPartitionType::Vert => Self::VERT };
        const fn final_partition(self, do_ext: bool, do_4way: bool, ptype: bool) -> PartitionType => if !do_ext { self.non_ext } else if !do_4way { self.three_way } else if ptype { self.four_way_b } else { self.four_way_a };
        const fn has_any_allowed(self, a: AllowedPartitions) -> bool => a.contains(self.non_ext) || a.contains(self.three_way) || a.contains(self.four_way_a) || a.contains(self.four_way_b);
    }
}

/// Source of the § 5.20.3.2 partition symbols shared by decoder and encoder.
pub trait PartitionSymbols {
    /// Error type returned by symbol operations.
    type Error: From<PartitionDecisionError>;
    /// A boolean `S()` symbol coded with the row of `selector`.
    fn flag(
        &mut self,
        syntax: &'static str,
        selector: TileCdfSelector,
        cdfs: &mut TileCdfSubset,
    ) -> Result<bool, Self::Error>;
    /// The `uneven_4way_partition_type` `L(1)` literal.
    fn bit(&mut self) -> Result<bool, Self::Error>;
}

impl PartitionSymbols for SymbolDecoder<'_> {
    type Error = PartitionDecisionError;
    #[expect(
        clippy::inline_always,
        reason = "constant selectors fold into a direct row read"
    )]
    #[inline(always)]
    fn flag(
        &mut self,
        _syntax: &'static str,
        selector: TileCdfSelector,
        cdfs: &mut TileCdfSubset,
    ) -> Result<bool, Self::Error> {
        Ok(cdfs.read_partition_flag(selector, self)?)
    }
    #[inline]
    fn bit(&mut self) -> Result<bool, Self::Error> {
        Ok(self
            .read_literal(1)
            .map_err(PartitionDecisionError::Literal)?
            != 0)
    }
}

impl PartitionDecisionError {
    crate_getters! {
        pub(crate) fn is_source_read_failure(&self) -> bool => matches!(self, Self::Literal(_)) || matches!(self, Self::Symbol(PartitionEntrySymbolReadError::Symbol(e)) if !matches!(e, CoreError::InvalidSymbolCdf { .. }));
    }
}

#[expect(clippy::inline_always, reason = "measured: once per partition node")]
#[inline(always)]
pub fn read_partition_decision<S: PartitionSymbols + ?Sized>(
    input: ReadPartitionDecisionInput,
    cdfs: &mut TileCdfSubset,
    symbols: &mut S,
) -> Result<PartitionType, S::Error> {
    if input.facts.allowed().count() == 0 {
        return Err(PartitionDecisionError::EmptyAllowedSet.into());
    }
    if let Some(partition) = input.facts.unread_partition() {
        return Ok(partition);
    }
    read_partition_symbols(input, cdfs, symbols)
}

#[expect(clippy::inline_always, reason = "measured: once per partition node")]
#[inline(always)]
pub(crate) fn read_partition_symbols<S: PartitionSymbols + ?Sized>(
    input: ReadPartitionDecisionInput,
    cdfs: &mut TileCdfSubset,
    symbols: &mut S,
) -> Result<PartitionType, S::Error> {
    let (facts, ctx, allowed) = (input.facts, input.partition_context, input.facts.allowed());
    if allowed.contains(PartitionType::None)
        && !symbols.flag("do_split", ctx.do_split_selector(), cdfs)?
    {
        return Ok(PartitionType::None);
    }
    if allowed.contains(PartitionType::Split)
        && symbols.flag(
            "do_square_split",
            input.square_split_context.do_square_split_selector(),
            cdfs,
        )?
    {
        return Ok(PartitionType::Split);
    }
    let rect_type = resolve_rect_type(facts, &ctx, cdfs, symbols)?;
    let partition = read_rect_partition(facts, &ctx, rect_type, cdfs, symbols)?;
    if !allowed.contains(partition) {
        return Err(PartitionDecisionError::FinalPartitionDisallowed { partition }.into());
    }
    Ok(partition)
}

#[expect(
    clippy::inline_always,
    reason = "measured: the walk keeps the context unpacked"
)]
#[inline(always)]
fn read_rect_partition<S: PartitionSymbols + ?Sized>(
    facts: PartitionDecisionFacts,
    ctx: &PartitionContextInput,
    rt: RectPartitionType,
    cdfs: &mut TileCdfSubset,
    sym: &mut S,
) -> Result<PartitionType, S::Error> {
    let (fam, allowed) = (RectPartitionFamily::for_rect_type(rt), facts.allowed());
    let (non_ext, ext3) = (
        allowed.contains(fam.non_ext),
        allowed.contains(fam.three_way),
    );
    let ext4 = allowed.contains(fam.four_way_a) || allowed.contains(fam.four_way_b);
    let ext = ext3 || ext4;
    let do_ext = if non_ext && ext {
        sym.flag("do_ext_partition", ctx.do_ext_partition_selector(rt), cdfs)?
    } else {
        ext
    };
    let do_4way = if !do_ext {
        false
    } else if ext3 && ext4 {
        sym.flag(
            "do_uneven_4way_partition",
            ctx.do_uneven_4way_partition_selector(rt),
            cdfs,
        )?
    } else {
        ext4
    };
    let ptype = if do_4way { sym.bit()? } else { false };
    Ok(fam.final_partition(do_ext, do_4way, ptype))
}

#[expect(
    clippy::inline_always,
    reason = "measured: the walk keeps the context unpacked"
)]
#[inline(always)]
fn resolve_rect_type<S: PartitionSymbols + ?Sized>(
    facts: PartitionDecisionFacts,
    ctx: &PartitionContextInput,
    cdfs: &mut TileCdfSubset,
    sym: &mut S,
) -> Result<RectPartitionType, S::Error> {
    if let Some(rt) = facts.rect_type() {
        return Ok(rt);
    }
    if !RectPartitionFamily::HORZ.has_any_allowed(facts.allowed()) {
        return Ok(RectPartitionType::Vert);
    }
    if !RectPartitionFamily::VERT.has_any_allowed(facts.allowed()) {
        return Ok(RectPartitionType::Horz);
    }
    Ok(if sym.flag("rect_type", ctx.rect_type_selector(), cdfs)? {
        RectPartitionType::Vert
    } else {
        RectPartitionType::Horz
    })
}

#[cfg(test)]
#[path = "partition_tests.rs"]
mod tests;
