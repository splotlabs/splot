// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.2 partition implied and allowed-set derivation.

use super::cdf::context::{PartitionContextInput, RectPartitionType as R, SquareSplitContextInput};
use super::partition::{AllowedPartitions, PartitionType as P, ReadPartitionDecisionInput};
use super::partition_size::{
    BlockSize, PartitionSizeError, h_partition_midsize, partition_subsize,
};

macro_rules! block_consts { ($($n:ident = $v:expr;)*) => { $(const $n: usize = $v;)* }; }
block_consts! {
    BLOCK_4X4 = 0; BLOCK_4X8 = 1; BLOCK_8X4 = 2; BLOCK_8X8 = 3; BLOCK_8X16 = 4; BLOCK_16X8 = 5;
    BLOCK_64X64 = 12; BLOCK_64X128 = 13; BLOCK_128X64 = 14; BLOCK_128X256 = 16;
    BLOCK_256X128 = 17; BLOCK_4X16 = 19; BLOCK_16X4 = 20; BLOCK_8X32 = 21; BLOCK_32X8 = 22;
    BLOCK_4X32 = 25; MEMO_SLOTS = 1 << 11; EDGE_MEMO_SLOTS = 256;
}
const UNREAD_SHIFT: u16 = 10;
const RECT_SHIFT: u16 = 14;
type Res<T> = Result<T, PartitionAllowedError>;

error_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum PartitionTreeType { Shared, LumaPart, ChromaPart }
    #[derive(Debug, thiserror::Error)]
    pub enum PartitionAllowedError {
        #[error("partition allowance size lookup failed: {0}")] Size(#[from] PartitionSizeError),
        #[error("{coordinate} coordinate overflow: {base} + {offset}")]
        CoordinateOverflow { coordinate: &'static str, base: usize, offset: usize },
        #[error("{operation} overflow: {left} * {right}")]
        ArithmeticOverflow { operation: &'static str, left: usize, right: usize },
    }
}
impl PartitionTreeType {
    crate_getters! {
        const fn is_luma_part(self) -> bool => matches!(self, Self::LumaPart);
        const fn is_chroma_part(self) -> bool => matches!(self, Self::ChromaPart);
    }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct PartitionFeatureFlags {
        enable_ext_partitions: bool, enable_uneven_4way_partitions: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PartitionAllowedInput {
        r: usize, c: usize, mi_rows: usize, mi_cols: usize, b_size: BlockSize,
        tree_type: PartitionTreeType, subsampling_x: bool, subsampling_y: bool,
        features: PartitionFeatureFlags, frame_is_intra: bool, mixed_region: bool,
        max_pb_aspect_ratio: usize, has_chroma: bool, chroma_offset: bool,
        num_planes: usize, known_chroma_luma_partition: Option<P>,
    }
}
impl PartitionFeatureFlags {
    pub_getters! {
        "Creates partition feature flags." #[must_use]
        const fn new(enable_ext_partitions: bool, enable_uneven_4way_partitions: bool) -> Self =>
            Self { enable_ext_partitions, enable_uneven_4way_partitions };
    }
}
impl PartitionAllowedInput {
    crate_getters! {
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn new(
            r: usize, c: usize, mi_rows: usize, mi_cols: usize, b_size: usize, tree_type: PartitionTreeType,
            subsampling_x: bool, subsampling_y: bool, features: PartitionFeatureFlags, frame_is_intra: bool,
            mixed_region: bool, max_pb_aspect_ratio: usize, has_chroma: bool, chroma_offset: bool,
            num_planes: usize, known_chroma_luma_partition: Option<P>,
        ) -> Res<Self> => Ok(Self {
            r, c, mi_rows, mi_cols, b_size: BlockSize::new(b_size)?, tree_type, subsampling_x, subsampling_y,
            features, frame_is_intra, mixed_region, max_pb_aspect_ratio, has_chroma, chroma_offset, num_planes,
            known_chroma_luma_partition,
        });
    }
}

/// Packed § 5.20.3.2 allowed set, unread partition, and rect direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartitionDecisionFacts(u16);
impl PartitionDecisionFacts {
    pub_getters! {
        "Allowed partitions." const fn allowed(self) -> AllowedPartitions => AllowedPartitions::from_bits(self.0);
        "Bundles facts with contexts for decision decode."
        const fn read_partition_decision_input(self, partition_context: PartitionContextInput, square_split_context: SquareSplitContextInput) -> ReadPartitionDecisionInput =>
            ReadPartitionDecisionInput { facts: self, partition_context, square_split_context };
    }
    crate_getters! {
        pub(crate) fn new(implied: Option<P>, allowed: AllowedPartitions, rect_type: Option<R>) -> Self {
            let unread = match implied { Some(p) if allowed.contains(p) => p.index(), _ if allowed.bits().is_power_of_two() => allowed.bits().trailing_zeros() as usize, _ => P::ALL.len() };
            let rect = match rect_type { None => 0, Some(R::Horz) => 1, Some(R::Vert) => 2 };
            Self(allowed.bits() | (unread as u16) << UNREAD_SHIFT | rect << RECT_SHIFT)
        }
        /// Implied or single-choice partition.
        pub const fn unread_partition(self) -> Option<P> { let i = (self.0 >> UNREAD_SHIFT & 15) as usize; if i < P::ALL.len() { Some(P::ALL[i]) } else { None } }
        pub(crate) const fn rect_type(self) -> Option<R> => match self.0 >> RECT_SHIFT { 1 => Some(R::Horz), 2 => Some(R::Vert), _ => None };
    }
}

crate_getters! {
    pub fn partition_decision_facts(input: PartitionAllowedInput) -> Res<(PartitionDecisionFacts, Option<P>)> {
        let implied = partition_implied(input)?;
        Ok((PartitionDecisionFacts::new(implied, init_allowed_partitions(input)?, rect_type_implied_by_bsize(input.b_size, input.tree_type)), implied))
    }
}

pub(crate) struct PartitionDecisionMemo {
    slots: [u16; MEMO_SLOTS],
    edge_keys: [u32; EDGE_MEMO_SLOTS],
    edge_facts: [u16; EDGE_MEMO_SLOTS],
}
impl Default for PartitionDecisionMemo {
    fn default() -> Self {
        Self {
            slots: [0; MEMO_SLOTS],
            edge_keys: [0; EDGE_MEMO_SLOTS],
            edge_facts: [0; EDGE_MEMO_SLOTS],
        }
    }
}
impl PartitionDecisionMemo {
    #[cfg(test)]
    pub(crate) fn facts(&mut self, input: PartitionAllowedInput) -> Res<PartitionDecisionFacts> {
        let (Some(rl), Some(cl), None) = (
            input.mi_rows.checked_sub(input.r),
            input.mi_cols.checked_sub(input.c),
            input.known_chroma_luma_partition,
        ) else {
            return derive_memo_facts(None, || Ok(input));
        };
        let flags = usize::from(input.chroma_offset)
            | usize::from(input.has_chroma) << 1
            | usize::from(input.mixed_region) << 3;
        self.facts_at(input.b_size, input.tree_type, flags, Some([rl, cl]), || {
            Ok(input)
        })
    }
    #[inline]
    pub(crate) fn facts_at<E: From<PartitionAllowedError>>(
        &mut self,
        b_size: BlockSize,
        tree_type: PartitionTreeType,
        flags: usize,
        edge_distance: Option<[usize; 2]>,
        input: impl FnOnce() -> Result<PartitionAllowedInput, E>,
    ) -> Result<PartitionDecisionFacts, E> {
        let slot = b_size.index() << 6 | (tree_type as usize) << 4 | flags & 15;
        let entry = if let Some([rows, cols]) = edge_distance
            && let [high, wide] = b_size.num_4x4()
            && (rows < high || cols < wide)
        {
            if rows == 0 || cols == 0 {
                None
            } else {
                self.edge_slot((slot | rows.min(high) << 11 | cols.min(wide) << 18) as u32)
            }
        } else {
            self.slots.get_mut(slot & (MEMO_SLOTS - 1))
        };
        match entry {
            Some(e) if *e != 0 => Ok(PartitionDecisionFacts(*e)),
            e => derive_memo_facts(e, input),
        }
    }
    fn edge_slot(&mut self, key: u32) -> Option<&mut u16> {
        let idx = (key.wrapping_mul(0x9E37_79B9) >> 24) as usize % EDGE_MEMO_SLOTS;
        let (stored, slot) = (self.edge_keys.get_mut(idx)?, self.edge_facts.get_mut(idx)?);
        if *stored != key {
            *stored = key;
            *slot = 0;
        }
        Some(slot)
    }
}

#[cold]
#[inline(never)]
pub(crate) fn derive_memo_facts<E: From<PartitionAllowedError>>(
    slot: Option<&mut u16>,
    input: impl FnOnce() -> Result<PartitionAllowedInput, E>,
) -> Result<PartitionDecisionFacts, E> {
    let (facts, _) = partition_decision_facts(input()?)?;
    if let Some(s) = slot {
        *s = facts.0;
    }
    Ok(facts)
}

crate_getters! {
    pub fn get_plane_residual_size(sub: BlockSize, plane: usize, sub_x: bool, sub_y: bool) -> Option<BlockSize> {
        let (sx, sy) = (plane > 0 && sub_x, plane > 0 && sub_y);
        let (rw, rh) = (sub.num_4x4_wide() >> usize::from(sx), sub.num_4x4_high() >> usize::from(sy));
        if (sx && rw == 0 && !sy && rh > 1) || (sy && rh == 0 && !sx && rw > 1) { return None; }
        BlockSize::from_4x4_dimensions(rw.max(1), rh.max(1))
    }
    pub(crate) fn rect_type_implied_by_bsize(b_size: BlockSize, tree: PartitionTreeType) -> Option<R> => match b_size.index() {
        BLOCK_4X8 | BLOCK_64X128 | BLOCK_128X256 | BLOCK_4X16 => Some(R::Horz),
        BLOCK_8X4 | BLOCK_128X64 | BLOCK_256X128 | BLOCK_16X4 => Some(R::Vert),
        BLOCK_8X16 | BLOCK_8X32 if tree.is_chroma_part() => Some(R::Horz),
        BLOCK_16X8 | BLOCK_32X8 if tree.is_chroma_part() => Some(R::Vert),
        _ => None,
    };
    pub(crate) fn partition_implied(i: PartitionAllowedInput) -> Res<Option<P>> {
        let idx = i.b_size.index();
        if idx == BLOCK_4X4 || idx >= BLOCK_4X32 || (i.tree_type.is_chroma_part() && idx == BLOCK_8X8) { return Ok(Some(P::None)); }
        if i.tree_type.is_chroma_part() && idx == BLOCK_64X64 && let Some(p) = i.known_chroma_luma_partition { return Ok(Some(p)); }
        partition_implied_at_boundary(i)
    }
    const fn is_chroma_offset_for_subsize(i: PartitionAllowedInput, sub: BlockSize) -> bool => (i.subsampling_y && sub.mi_height_log2() == 0) || (i.subsampling_x && sub.mi_width_log2() == 0);
    fn cadd(coordinate: &'static str, base: usize, offset: usize) -> Res<usize> => base.checked_add(offset).ok_or(PartitionAllowedError::CoordinateOverflow { coordinate, base, offset });
    fn cmul(operation: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_mul(right).ok_or(PartitionAllowedError::ArithmeticOverflow { operation, left, right });
    const fn partition_rect_type(p: P) -> Option<R> => match p { P::Horz | P::Horz3 | P::Horz4A | P::Horz4B => Some(R::Horz), P::Vert | P::Vert3 | P::Vert4A | P::Vert4B => Some(R::Vert), P::None | P::Split => None };
}

pub(crate) fn partition_implied_at_boundary(i: PartitionAllowedInput) -> Res<Option<P>> {
    let [h4, w4] = i.b_size.num_4x4();
    let (has_rows, has_cols) = (
        cadd("r", i.r, h4 >> 1)? < i.mi_rows,
        cadd("c", i.c, w4 >> 1)? < i.mi_cols,
    );
    if has_rows && has_cols {
        return Ok(None);
    }
    if w4 == h4 {
        return Ok(Some(if has_rows { P::Vert } else { P::Horz }));
    }
    if h4 > w4 {
        if !has_rows || (w4 >= 4 && cadd("c", i.c, w4 >> 2)? >= i.mi_cols) {
            return Ok(Some(P::Horz));
        }
    } else if !has_cols || (h4 >= 4 && cadd("r", i.r, h4 >> 2)? >= i.mi_rows) {
        return Ok(Some(P::Vert));
    }
    Ok(None)
}

pub(crate) fn is_partition_allowed(i: PartitionAllowedInput, p: P) -> Res<bool> {
    let Some(sub) = partition_subsize(p, i.b_size) else {
        return Ok(false);
    };
    if !i.frame_is_intra && i.mixed_region && sub.index() == BLOCK_4X4 {
        return Ok(false);
    }
    let prt = partition_rect_type(p);
    if let Some(rt) = rect_type_implied_by_bsize(i.b_size, i.tree_type)
        && prt.is_some_and(|x| x != rt)
    {
        return Ok(false);
    }
    let (bw, bh) = (sub.width_samples(), sub.height_samples());
    if (bw > cmul("bh * MaxPbAspectRatio", bh, i.max_pb_aspect_ratio)?
        || bh > cmul("bw * MaxPbAspectRatio", bw, i.max_pb_aspect_ratio)?)
        && (p == P::None || bw >= cmul("bh * 8", bh, 8)? || bh >= cmul("bw * 8", bw, 8)?)
    {
        return Ok(false);
    }
    let mut co = i.chroma_offset;
    if i.has_chroma && !i.tree_type.is_chroma_part() && !co {
        co = is_chroma_offset_for_subsize(i, sub)
            || (p == P::Horz3
                && !(i.b_size.index() == BLOCK_8X32 && i.subsampling_x)
                && h_partition_midsize(i.b_size)
                    .is_some_and(|m| is_chroma_offset_for_subsize(i, m)));
    }
    let [bh4, bw4] = i.b_size.num_4x4();
    let check_c = i.tree_type.is_luma_part()
        && bw4 * 4 >= 64
        && bh4 * 4 >= 64
        && get_plane_residual_size(i.b_size, 1, i.subsampling_x, i.subsampling_y).is_some();
    if ((i.has_chroma && !co && !i.tree_type.is_luma_part()) || check_c)
        && get_plane_residual_size(sub, 1, i.subsampling_x, i.subsampling_y).is_none()
    {
        return Ok(false);
    }
    if !partition_feature_allowed(i, p, bw4 * 4, bh4 * 4) {
        return Ok(false);
    }
    if p == P::None {
        let has_rows = cadd("r", i.r, bh4 >> 1)? < i.mi_rows;
        let has_cols = cadd("c", i.c, bw4 >> 1)? < i.mi_cols;
        if (!i.tree_type.is_chroma_part() || i.b_size.index() != BLOCK_8X8)
            && (!has_rows || !has_cols)
        {
            return Ok(false);
        }
    }
    if i.has_chroma && !i.tree_type.is_luma_part() && i.num_planes > 1 && co {
        return chroma_offset_block_coded(i, p, sub);
    }
    Ok(true)
}

pub(crate) fn init_allowed_partitions(input: PartitionAllowedInput) -> Res<AllowedPartitions> {
    let (mut flags, mut any) = ([false; P::ALL.len()], false);
    for p in P::ALL {
        let ok = is_partition_allowed(input, p)?;
        flags[p.index()] = ok;
        any |= ok;
    }
    if !any {
        flags[P::None.index()] = true;
    }
    Ok(AllowedPartitions::new(flags))
}

fn partition_feature_allowed(i: PartitionAllowedInput, p: P, w: usize, h: usize) -> bool {
    let Some(rt) = partition_rect_type(p) else {
        return true;
    };
    let is_4way = matches!(p, P::Horz4A | P::Horz4B | P::Vert4A | P::Vert4B);
    if (is_4way || matches!(p, P::Horz3 | P::Vert3))
        && !(i.features.enable_ext_partitions
            && (!i.tree_type.is_chroma_part()
                || (rt == R::Horz && h > 16 && w > 8)
                || (rt == R::Vert && w > 16 && h > 8)))
    {
        return false;
    }
    !is_4way
        || (i.features.enable_uneven_4way_partitions
            && (!i.tree_type.is_chroma_part()
                || (rt == R::Horz && h == 64)
                || (rt == R::Vert && w == 64)))
}

fn chroma_offset_block_coded(i: PartitionAllowedInput, p: P, sub: BlockSize) -> Res<bool> {
    let sc = |coord, base, s, v| cadd(coord, base, cmul("partition coordinate offset", s, v)?);
    let (r, c) = match p {
        P::Horz => (cadd("r", i.r, i.b_size.num_4x4_high() >> 1)?, i.c),
        P::Vert => (i.r, cadd("c", i.c, i.b_size.num_4x4_wide() >> 1)?),
        P::Horz3 => (sc("r", i.r, 3, i.b_size.num_4x4_high() >> 2)?, i.c),
        P::Vert3 => (i.r, sc("c", i.c, 3, i.b_size.num_4x4_wide() >> 2)?),
        P::Horz4A | P::Horz4B => (sc("r", i.r, 7, sub.num_4x4_high())?, i.c),
        P::Vert4A | P::Vert4B => (i.r, sc("c", i.c, 7, sub.num_4x4_wide())?),
        _ => return Ok(true),
    };
    Ok(r < i.mi_rows && c < i.mi_cols)
}

#[cfg(test)]
mod memo_tests {
    use super::*;
    const FAR: usize = 1 << 12;

    fn expand(
        inputs: Vec<PartitionAllowedInput>,
        count: usize,
        vary: impl Fn(PartitionAllowedInput, usize) -> PartitionAllowedInput,
    ) -> Vec<PartitionAllowedInput> {
        inputs
            .into_iter()
            .flat_map(|i| (0..count).map(move |idx| (i, idx)))
            .map(|(i, idx)| vary(i, idx))
            .collect()
    }
    fn far_input() -> PartitionAllowedInput {
        PartitionAllowedInput::new(
            FAR,
            FAR,
            2 * FAR,
            2 * FAR,
            0,
            PartitionTreeType::Shared,
            false,
            false,
            PartitionFeatureFlags::new(false, false),
            false,
            false,
            8,
            false,
            false,
            1,
            None,
        )
        .unwrap()
    }
    fn frame_keys() -> Vec<PartitionAllowedInput> {
        let keys = expand(vec![far_input()], 4, |i, idx| PartitionAllowedInput {
            subsampling_x: idx & 2 != 0,
            subsampling_y: idx & 1 != 0,
            ..i
        });
        let keys = expand(keys, 4, |i, idx| PartitionAllowedInput {
            features: PartitionFeatureFlags::new(idx & 2 != 0, idx & 1 != 0),
            ..i
        });
        let keys = expand(keys, 2, |i, idx| PartitionAllowedInput {
            frame_is_intra: idx != 0,
            ..i
        });
        let keys = expand(keys, 2, |i, idx| PartitionAllowedInput {
            max_pb_aspect_ratio: if idx == 0 { 4 } else { 8 },
            ..i
        });
        expand(keys, 2, |i, idx| PartitionAllowedInput {
            num_planes: if idx == 0 { 1 } else { 3 },
            ..i
        })
    }
    fn block_inputs(base: PartitionAllowedInput) -> Vec<PartitionAllowedInput> {
        let keys = expand(vec![base], 29, |i, idx| PartitionAllowedInput {
            b_size: BlockSize::new(idx).unwrap(),
            ..i
        });
        let keys = expand(keys, 3, |i, idx| PartitionAllowedInput {
            tree_type: [
                PartitionTreeType::Shared,
                PartitionTreeType::LumaPart,
                PartitionTreeType::ChromaPart,
            ][idx],
            ..i
        });
        expand(keys, 8, |i, idx| PartitionAllowedInput {
            chroma_offset: idx & 1 != 0,
            has_chroma: idx & 2 != 0,
            mixed_region: idx & 4 != 0,
            ..i
        })
    }
    #[test]
    fn interior_memo_matches_direct_for_every_input() {
        for base in frame_keys() {
            let mut memo = PartitionDecisionMemo::default();
            for input in block_inputs(base) {
                let expected = partition_decision_facts(input).unwrap().0;
                assert_eq!(memo.facts(input).unwrap(), expected);
                assert_eq!(memo.facts(input).unwrap(), expected);
            }
        }
    }
    #[test]
    fn boundary_memo_matches_direct_at_edge_distances() {
        let base = PartitionAllowedInput {
            subsampling_x: true,
            subsampling_y: true,
            features: PartitionFeatureFlags::new(true, true),
            num_planes: 3,
            ..far_input()
        };
        let mut memo = PartitionDecisionMemo::default();
        for mut input in block_inputs(base) {
            let [h, w] = input.b_size.num_4x4();
            for dr in [1, (h / 2).max(1), h] {
                for dc in [1, (w / 2).max(1), w] {
                    input.mi_rows = input.r + dr;
                    input.mi_cols = input.c + dc;
                    let expected = partition_decision_facts(input).unwrap().0;
                    assert_eq!(memo.facts(input).unwrap(), expected);
                    assert_eq!(memo.facts(input).unwrap(), expected);
                }
            }
        }
    }
}
