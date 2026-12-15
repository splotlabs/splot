// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Implicit reference-map ranking (AV2 § 7.7 `get_ref_frames()`).

use super::size::floor_log2;
use crate::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
use crate::types::{EmbeddedLayerId, TemporalLayerId};
pub(crate) const NUM_REF_FRAMES: usize = 16;
pub(crate) const REFS_PER_FRAME: u32 = 7;
/// Sentinel order hint marking a restricted reference frame (`RESTRICTED_OH`, AV2 § 3).
pub const RESTRICTED_OH: i32 = -1;
/// Unsigned representation of [`RESTRICTED_OH`] in reference-state tables.
pub const RESTRICTED_ORDER_HINT: u32 = u32::MAX;
const DIST_WEIGHT_BITS: u32 = 6;
const DECAY_DIST_CAP: i32 = 6;
const DIST_SCORE_LOOKUP: [i32; (DECAY_DIST_CAP as usize) + 1] = [0, 64, 96, 112, 120, 124, 126];
pub_structs! {
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(crate) struct RefSlot {
        pub valid: bool, pub order_hint: i32, pub base_q_idx: u32, pub counter: u32,
        pub mlayer_id: u8, pub tlayer_id: u8, pub width: u32, pub height: u32,
    }
    #[derive(Debug, Clone)]
    pub(crate) struct GetRefFramesInput<'a> {
        pub num_ref_frames: u32, pub slots: [RefSlot; NUM_REF_FRAMES], pub order_hint: i32,
        pub obu_mlayer_id: u8, pub obu_tlayer_id: u8, pub allowed_frames: i32,
        pub is_bridge: bool, pub bridge_frame_ref_idx: u32, pub frame_width: u32,
        pub frame_height: u32, pub mlayer_dependency_map: Option<&'a MLayerDependencyMap>,
        pub tlayer_dependency_map: Option<&'a TLayerDependencyMap>,
    }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct GetRefFrames { pub num_total_refs: u32, pub ref_frame_idx: RefIdxBuf }
    #[derive(Debug, Clone, Copy, Default)]
    struct Ranked { index: u32, score: i32, order_hint: i32, distance: i32, base_q_idx: u32, layer: u8 }
}
impl GetRefFramesInput<'_> {
    fn layer_depends_on(&self, slot: &RefSlot) -> bool {
        let m = EmbeddedLayerId::from_bits(self.obu_mlayer_id);
        let mlayer_ok = self
            .mlayer_dependency_map
            .is_none_or(|map| map.depends_on(m, EmbeddedLayerId::from_bits(slot.mlayer_id)));
        let tlayer_ok = self.tlayer_dependency_map.is_none_or(|map| {
            map.depends_on(
                m,
                TemporalLayerId::from_bits(self.obu_tlayer_id),
                TemporalLayerId::from_bits(slot.tlayer_id),
            )
        });
        mlayer_ok && tlayer_ok
    }
}
/// Stack-resident list of at most `REFS_PER_FRAME` reference slot indices or order hints.
#[derive(Clone, Default)]
pub struct RefIdxBuf {
    entries: [u32; REFS_PER_FRAME as usize],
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
fn first_slot_with_ref(slots: &[RefSlot], i: usize) -> bool {
    slots[i].valid
        && !slots[..i]
            .iter()
            .any(|s| s.valid && s.counter == slots[i].counter)
}
fn valid_ref_frame_size(check_res: bool, frame_w: u32, frame_h: u32, slot: &RefSlot) -> bool {
    !check_res
        || (frame_w >= slot.width.div_ceil(2)
            && frame_h >= slot.height.div_ceil(2)
            && frame_w <= slot.width.saturating_mul(16)
            && frame_h <= slot.height.saturating_mul(16))
}
pub(crate) fn get_ref_frames(input: &GetRefFramesInput<'_>, check_res: bool) -> GetRefFrames {
    let num_ref_frames = (input.num_ref_frames as usize).min(NUM_REF_FRAMES);
    let active_num_ref_frames = REFS_PER_FRAME.min(input.num_ref_frames);
    let mut map_order_hint = [None; NUM_REF_FRAMES];
    let mut max_disp = 0i32;
    for (i, mapped) in map_order_hint.iter_mut().enumerate().take(num_ref_frames) {
        let slot = &input.slots[i];
        if first_slot_with_ref(&input.slots, i)
            && slot.order_hint != RESTRICTED_OH
            && (!input.is_bridge || i as u32 == input.bridge_frame_ref_idx)
            && (input.allowed_frames & (1i32 << i)) != 0
            && input.layer_depends_on(slot)
        {
            if valid_ref_frame_size(check_res, input.frame_width, input.frame_height, slot) {
                *mapped = Some(slot.order_hint);
            }
            max_disp = max_disp.max(slot.order_hint);
        }
    }
    let mut ranked = [Ranked::default(); NUM_REF_FRAMES];
    let (mut ranked_len, mut min_q, mut max_q) = (0usize, 0u32, 0u32);
    for (i, &mapped) in map_order_hint.iter().enumerate().take(num_ref_frames) {
        let Some(d) = mapped else { continue };
        let slot = &input.slots[i];
        let q = slot.base_q_idx;
        let disp_diff = get_relative_dist(input.order_hint, d);
        let t_dist = disp_diff.abs() + i32::from(input.obu_mlayer_id) - i32::from(slot.mlayer_id);
        let mut score = if max_disp > input.order_hint {
            (t_dist << DIST_WEIGHT_BITS) + q as i32
        } else {
            DIST_SCORE_LOOKUP[t_dist.clamp(0, DECAY_DIST_CAP) as usize]
                + (t_dist - DECAY_DIST_CAP).max(0)
                + q as i32
        };
        let area = u64::from(slot.width).saturating_mul(u64::from(slot.height));
        score -= (floor_log2(area) as i32) << 5;
        if !ranked[..ranked_len]
            .iter()
            .any(|r| r.order_hint == d && r.score == score && r.layer == slot.mlayer_id)
        {
            (min_q, max_q) = if ranked_len == 0 {
                (q, q)
            } else {
                (min_q.min(q), max_q.max(q))
            };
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
    if ranked_len as u32 > REFS_PER_FRAME
        && let Some(unmapped) = get_unmapped_ref(&ranked[..ranked_len], (max_q + min_q).div_ceil(2))
    {
        ranked[unmapped].score = 0x7fff_ffff;
    }
    ranked[..ranked_len].sort_by_key(|r| r.score);
    let mut num_total_refs = (ranked_len as u32).min(active_num_ref_frames);
    let mut ref_frame_idx: RefIdxBuf = ranked[..ranked_len]
        .iter()
        .take(num_total_refs as usize)
        .map(|r| r.index)
        .collect();
    if check_res && !input.is_bridge {
        for i in 0..num_ref_frames {
            let slot = &input.slots[i];
            if slot.valid
                && slot.order_hint == RESTRICTED_OH
                && input.layer_depends_on(slot)
                && (input.allowed_frames & (1i32 << i)) != 0
                && num_total_refs < active_num_ref_frames
            {
                ref_frame_idx.push(i as u32);
                num_total_refs += 1;
            }
        }
    }
    GetRefFrames {
        num_total_refs,
        ref_frame_idx,
    }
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
    fn slot(order_hint: i32, base_q_idx: u32, counter: u32) -> RefSlot {
        RefSlot {
            valid: true,
            order_hint,
            base_q_idx,
            counter,
            mlayer_id: 0,
            tlayer_id: 0,
            width: 64,
            height: 64,
        }
    }
    fn base_input() -> GetRefFramesInput<'static> {
        GetRefFramesInput {
            num_ref_frames: 8,
            slots: [RefSlot::default(); NUM_REF_FRAMES],
            order_hint: 0,
            obu_mlayer_id: 0,
            obu_tlayer_id: 0,
            allowed_frames: -1,
            is_bridge: false,
            bridge_frame_ref_idx: 0,
            frame_width: 64,
            frame_height: 64,
            mlayer_dependency_map: None,
            tlayer_dependency_map: None,
        }
    }
    fn assert_refs(res: &GetRefFrames, exp: &[u32]) {
        assert_eq!(res.num_total_refs, exp.len() as u32);
        assert_eq!(res.ref_frame_idx.as_slice(), exp);
    }
    #[test]
    fn minimal_single_valid_slot_after_key_yields_one_ref() {
        let mut inp = base_input();
        inp.slots[0] = slot(0, 70, 0);
        inp.order_hint = 1;
        assert_refs(&get_ref_frames(&inp, false), &[0]);
        assert_refs(&get_ref_frames(&inp, true), &[0]);
    }
    #[test]
    fn no_valid_slot_yields_zero_refs() {
        assert_refs(&get_ref_frames(&base_input(), false), &[]);
    }
    #[test]
    fn equal_ref_counter_collapses_to_first_slot() {
        let mut inp = base_input();
        inp.slots[0] = slot(4, 100, 5);
        inp.slots[3] = inp.slots[0];
        inp.order_hint = 8;
        assert_refs(&get_ref_frames(&inp, false), &[0]);
    }
    #[test]
    fn two_distinct_refs_rank_by_score() {
        let mut inp = base_input();
        inp.order_hint = 10;
        inp.slots[0] = slot(8, 40, 1);
        inp.slots[1] = slot(5, 40, 2);
        assert_refs(&get_ref_frames(&inp, false), &[0, 1]);
    }
    #[test]
    fn active_num_ref_frames_caps_the_result() {
        let mut inp = base_input();
        inp.order_hint = 100;
        for i in 0..8u32 {
            inp.slots[i as usize] = slot((90 - i * 3) as i32, 50 + i, i);
        }
        let res = get_ref_frames(&inp, false);
        assert_eq!((res.num_total_refs, res.ref_frame_idx.len()), (7, 7));
        assert!(res.ref_frame_idx.iter().all(|&idx| idx < 8));
    }
    #[test]
    fn restricted_frame_appended_only_with_check_res() {
        let mut inp = base_input();
        inp.order_hint = 10;
        inp.slots[0] = slot(8, 40, 1);
        inp.slots[1] = slot(RESTRICTED_OH, 40, 2);
        assert_refs(&get_ref_frames(&inp, false), &[0]);
        assert_refs(&get_ref_frames(&inp, true), &[0, 1]);
    }
    #[test]
    fn check_res_drops_resolution_incompatible_reference() {
        let mut inp = base_input();
        (inp.frame_width, inp.frame_height, inp.order_hint) = (1280, 720, 5);
        inp.slots[0] = slot(4, 40, 1);
        assert_refs(&get_ref_frames(&inp, false), &[0]);
        assert_refs(&get_ref_frames(&inp, true), &[]);
    }
    #[test]
    fn allowed_frames_mask_excludes_slot() {
        let mut inp = base_input();
        inp.order_hint = 10;
        inp.slots[0] = slot(8, 40, 1);
        inp.allowed_frames = !1;
        assert_refs(&get_ref_frames(&inp, false), &[]);
    }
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
    #[test]
    fn tlayer_dependency_map_filters_scored_and_restricted_slots() {
        let tmap = TLayerDependencyMap::default_for(
            TemporalLayerId::from_bits(3),
            EmbeddedLayerId::from_bits(0),
        );
        let mmap = MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(0));
        let mut inp = base_input();
        (inp.obu_tlayer_id, inp.order_hint) = (1, 10);
        (inp.mlayer_dependency_map, inp.tlayer_dependency_map) = (Some(&mmap), Some(&tmap));
        for (i, (oh, tl)) in [(8, 0), (9, 2), (RESTRICTED_OH, 3)].into_iter().enumerate() {
            inp.slots[i] = RefSlot {
                tlayer_id: tl,
                ..slot(oh, 40, i as u32 + 1)
            };
        }
        assert_refs(&get_ref_frames(&inp, true), &[0]);
    }
}
