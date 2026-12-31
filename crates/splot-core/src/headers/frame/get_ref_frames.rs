// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Implicit reference-map ranking (AV2 § 7.7 `get_ref_frames()`).

use super::REFS_PER_FRAME;
use super::info::FrameLayerIds;
use super::inter::InterFrameContext;
use super::ref_state::{RefSlotFacts, ReferenceHeaderState};
use super::size::{FrameSize, floor_log2};
use crate::headers::sequence::{MAX_REF_FRAMES, SequenceHeader};
/// Sentinel order hint marking a restricted reference frame (`RESTRICTED_OH`, AV2 § 3).
pub const RESTRICTED_OH: i32 = -1;
/// Unsigned representation of [`RESTRICTED_OH`] in reference-state tables.
pub const RESTRICTED_ORDER_HINT: u32 = u32::MAX;
const DIST_WEIGHT_BITS: u32 = 6;
const DECAY_DIST_CAP: i32 = 6;
const DIST_SCORE_LOOKUP: [i32; (DECAY_DIST_CAP as usize) + 1] = [0, 64, 96, 112, 120, 124, 126];
#[derive(Debug, Clone, Copy, Default)]
struct Ranked {
    index: u32,
    score: i32,
    order_hint: i32,
    distance: i32,
    base_q_idx: u32,
    layer: u8,
}
/// Stack-resident list of at most `REFS_PER_FRAME` reference slot indices or order hints.
#[derive(Clone, Default)]
pub struct RefIdxBuf {
    entries: [u32; REFS_PER_FRAME],
    len: u8,
}
impl RefIdxBuf {
    /// Returns the active entries.
    #[must_use]
    pub fn as_slice(&self) -> &[u32] {
        &self.entries[..self.len as usize]
    }
    pub(crate) fn push(&mut self, value: u32) {
        if let Some(slot) = self.entries.get_mut(self.len as usize) {
            *slot = value;
            self.len += 1;
        }
    }
}
impl core::ops::Deref for RefIdxBuf {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        self.as_slice()
    }
}
impl core::fmt::Debug for RefIdxBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
impl PartialEq for RefIdxBuf {
    fn eq(&self, other: &Self) -> bool {
        self[..] == other[..]
    }
}
impl Eq for RefIdxBuf {}
impl PartialEq<Vec<u32>> for RefIdxBuf {
    fn eq(&self, other: &Vec<u32>) -> bool {
        self[..] == other[..]
    }
}
impl<'a> IntoIterator for &'a RefIdxBuf {
    type Item = &'a u32;
    type IntoIter = core::slice::Iter<'a, u32>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl FromIterator<u32> for RefIdxBuf {
    fn from_iter<I: IntoIterator<Item = u32>>(iter: I) -> Self {
        let mut buf = Self::default();
        for value in iter {
            buf.push(value);
        }
        buf
    }
}
/// Signed distance between two order hints with `RESTRICTED_OH` sentinels (AV2 § 5.18.3.1).
#[inline]
pub fn get_relative_dist(a: i32, b: i32) -> i32 {
    match (a == RESTRICTED_OH, b == RESTRICTED_OH) {
        (true, true) => 0,
        (true, false) => 127,
        (false, true) => -127,
        (false, false) => (a - b).clamp(-127, 127),
    }
}
/// A list or slot index and its non-restricted display order hint for AV2 § 7.9.1.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReferenceOrderEntry {
    /// Index in the caller's reference list or slot table.
    pub index: usize,
    order_hint: i32,
}
impl ReferenceOrderEntry {
    /// Returns an entry for a non-negative signed display order hint.
    #[must_use]
    pub fn new(index: usize, order_hint: u32) -> Option<Self> {
        Some(Self {
            index,
            order_hint: i32::try_from(order_hint).ok()?,
        })
    }
    /// The display order hint used for temporal distances.
    #[must_use]
    pub const fn order_hint(self) -> i32 {
        self.order_hint
    }
}
/// Reference indices and order hints in AV2 § 7.9.1 `sortRef` order.
#[derive(Debug)]
pub struct ReferenceOrder<'a> {
    /// Each reference retains its caller's index.
    pub sorted: &'a [ReferenceOrderEntry],
    /// Position of the final past reference in `sorted` (`curIdx`).
    pub past_index: Option<usize>,
    current: i32,
}
impl<'a> ReferenceOrder<'a> {
    /// Orders available references using the specified swap order, including ties.
    pub fn new(refs: &'a mut [ReferenceOrderEntry], current: i32) -> Self {
        for i in 0..refs.len() {
            for j in i + 1..refs.len() {
                if refs[j].order_hint < refs[i].order_hint {
                    refs.swap(i, j);
                }
            }
        }
        let past_index = refs.iter().rposition(|e| e.order_hint < current);
        Self {
            sorted: refs,
            past_index,
            current,
        }
    }
    /// The closest past reference and its TIP partner from § 7.9.1.
    #[must_use]
    pub fn tip_pair(&self) -> Option<[ReferenceOrderEntry; 2]> {
        let past = self.past_index?;
        let partner = if self.sorted.last()?.order_hint > self.current {
            past.checked_add(1)?
        } else {
            past.checked_sub(1)?
        };
        Some([*self.sorted.get(past)?, *self.sorted.get(partner)?])
    }
}
fn slot_indices(mut mask: u32) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros();
        mask &= mask - 1;
        Some(i as usize)
    })
}
fn valid_ref_frame_size(frame: FrameSize, slot: &RefSlotFacts) -> bool {
    frame.width >= slot.width.div_ceil(2)
        && frame.height >= slot.height.div_ceil(2)
        && frame.width <= slot.width.saturating_mul(16)
        && frame.height <= slot.height.saturating_mul(16)
}
/// Rank the first slot of each counter. All eligible slots count toward the
/// order-hint requirement, even when restricted or too large for this frame.
pub(super) fn derive_implicit_ref_map(
    seq: &SequenceHeader,
    ctx: &InterFrameContext,
    refs: Option<&ReferenceHeaderState>,
    check_res: bool,
    frame_size: Option<FrameSize>,
) -> Option<RefIdxBuf> {
    let n = usize::from(seq.inter.num_ref_frames).min(MAX_REF_FRAMES);
    let state = refs.filter(|s| !s.has_unknown_slots_below(n))?;
    let allowed =
        ctx.ras_long_term_ref_mask.unwrap_or(u32::MAX) & state.allowed_frames.unwrap_or(u32::MAX);
    let layers = FrameLayerIds {
        mlayer: ctx.obu_mlayer_id,
        tlayer: ctx.obu_tlayer_id,
    };
    let frame = frame_size.unwrap_or(FrameSize::new(0, 0));
    let mut valid_count = 0;
    let (mut candidates, mut restricted) = (0u32, 0u32);
    let current = ctx.order_hint.unwrap_or(0).min(i32::MAX as u32) as i32;
    let mut max_disp = 0;
    let active = super::info::all_frames_mask(n.min(state.active_len()) as u32);
    for i in slot_indices(allowed & active) {
        let bit = 1 << i;
        let Some(slot) = state.slots[i].facts() else {
            continue;
        };
        if !layers.includes(seq, slot) {
            continue;
        }
        valid_count += 1;
        if slot.order_hint == RESTRICTED_ORDER_HINT {
            restricted |= bit;
        } else if state.is_first_counter_slot(i) {
            max_disp = max_disp.max(slot.order_hint);
            if !check_res || valid_ref_frame_size(frame, slot) {
                candidates |= bit;
            }
        }
    }
    if valid_count > 1 && (ctx.order_hint.is_none() || check_res && frame_size.is_none()) {
        return None;
    }
    let future = max_disp.min(i32::MAX as u32) > current as u32;
    let mut ranked = [Ranked::default(); MAX_REF_FRAMES];
    let (mut ranked_len, mut min_q, mut max_q) = (0usize, u32::MAX, 0u32);
    for i in slot_indices(candidates) {
        let slot = state.slots[i].facts()?;
        let d = slot.order_hint.min(i32::MAX as u32) as i32;
        let q = slot.base_q_idx;
        let disp_diff = get_relative_dist(current, d);
        let t_dist = disp_diff.abs() + i32::from(layers.mlayer.get()) - i32::from(slot.mlayer_id);
        let mut score = if future {
            (t_dist << DIST_WEIGHT_BITS) + q as i32
        } else {
            DIST_SCORE_LOOKUP[t_dist.clamp(0, DECAY_DIST_CAP) as usize]
                + (t_dist - DECAY_DIST_CAP).max(0)
                + q as i32
        };
        score -= (floor_log2(u64::from(slot.width) * u64::from(slot.height)) as i32) << 5;
        if !ranked[..ranked_len]
            .iter()
            .any(|r| r.order_hint == d && r.score == score && r.layer == slot.mlayer_id)
        {
            min_q = min_q.min(q);
            max_q = max_q.max(q);
            ranked[ranked_len] = Ranked {
                index: i as u32,
                score,
                order_hint: d,
                distance: disp_diff,
                base_q_idx: q,
                layer: slot.mlayer_id,
            };
            ranked_len += 1;
        }
    }
    if ranked_len > REFS_PER_FRAME
        && let Some(unmapped) = get_unmapped_ref(&ranked[..ranked_len], (max_q + min_q).div_ceil(2))
    {
        ranked[unmapped].score = 0x7fff_ffff;
    }
    for i in 1..ranked_len {
        let mut j = i;
        while j > 0 && ranked[j].score < ranked[j - 1].score {
            ranked.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut ref_frame_idx: RefIdxBuf = ranked[..ranked_len.min(REFS_PER_FRAME)]
        .iter()
        .map(|r| r.index)
        .collect();
    if check_res {
        for i in slot_indices(restricted).take(REFS_PER_FRAME - ref_frame_idx.len()) {
            ref_frame_idx.push(i as u32);
        }
    }
    Some(ref_frame_idx)
}
fn get_unmapped_ref(ranked: &[Ranked], q_thresh: u32) -> Option<usize> {
    let mut sides = [(0u32, 0i32, 0usize); 2];
    for (i, r) in ranked.iter().enumerate() {
        if r.base_q_idx >= q_thresh && r.distance != 0 {
            let (count, max_dist, idx) = &mut sides[usize::from(r.distance < 0)];
            let dist = r.distance.abs();
            if dist > *max_dist {
                (*max_dist, *idx) = (dist, i);
            }
            *count += 1;
        }
    }
    let [
        (n_past, max_past, past_idx),
        (n_future, max_future, future_idx),
    ] = sides;
    if n_past > n_future || (n_past == n_future && n_past > 0 && max_past >= max_future) {
        Some(past_idx)
    } else if n_future > 0 {
        Some(future_idx)
    } else {
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tip_partner_at_the_current_hint_depends_on_a_later_reference() {
        let entry = |(i, h)| ReferenceOrderEntry::new(i, h).unwrap();
        assert!(ReferenceOrderEntry::new(2, RESTRICTED_ORDER_HINT).is_none());
        let mut refs = [(1, 10), (4, 9), (0, 7), (3, 12)].map(entry);
        assert_eq!(
            ReferenceOrder::new(&mut refs, 10).tip_pair(),
            Some([(4, 9), (1, 10)].map(entry))
        );
        assert_eq!(
            ReferenceOrder::new(&mut refs[..3], 10).tip_pair(),
            Some([(4, 9), (0, 7)].map(entry))
        );
    }
    #[test]
    fn get_relative_dist_clamps_and_handles_sentinels() {
        for (a, b, exp) in [
            (10, 8, 2),
            (8, 10, -2),
            (200, 0, 127),
            (0, 200, -127),
            (RESTRICTED_OH, RESTRICTED_OH, 0),
            (RESTRICTED_OH, 5, 127),
            (5, RESTRICTED_OH, -127),
        ] {
            assert_eq!(get_relative_dist(a, b), exp);
        }
    }
}
