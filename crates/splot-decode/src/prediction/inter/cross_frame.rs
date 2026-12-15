// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{
    RESTRICTED_ORDER_HINT, RefSlotFacts, ReferenceHeaderState, floor_log2, get_relative_dist,
};

const PRIMARY_REF_NONE: u8 = 7;
const PRIMARY_REF_CHOOSE: u8 = 8;
const INITIAL_QP_DIFF: u32 = 512;

macro_rules! cf_fn {
    ($( $(#[$a:meta])* $v:vis fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v fn $n($($p)*) -> $r $b)* };
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum ResolvedCdfLoad { Default, LoadSlot { primary: u32, blend: Option<u32> }, OutOfRangePrimary { index: u8, reference_count: usize }, }
}
pub_structs! { #[derive(Clone, Copy)] struct RankedRef { index: u8, qp_diff: u32, order_hint: i32, ratio: i32, } }

impl RankedRef {
    const NONE: Self = Self {
        index: PRIMARY_REF_NONE,
        qp_diff: INITIAL_QP_DIFF,
        order_hint: 0,
        ratio: 0,
    };
    cf_fn! {
        fn from_facts(i: usize, f: &RefSlotFacts, qp: u32) -> Self {
            Self { index: u8::try_from(i).unwrap_or(PRIMARY_REF_NONE), qp_diff: f.base_q_idx.abs_diff(qp), order_hint: i32::try_from(f.order_hint).unwrap_or(i32::MAX), ratio: floor_log2(u64::from(f.width) * u64::from(f.height)) as i32 }
        }
        fn beats(self, o: Self, oh: i32) -> bool {
            self.qp_diff < o.qp_diff || (self.qp_diff == o.qp_diff && is_ref_better(oh, self.order_hint, o.order_hint, self.ratio, o.ratio))
        }
    }
}

cf_fn! {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn resolve_cdf_load(
        sig: Option<bool>, pref: Option<u8>, disable: Option<bool>, ridx: &[u32], rs: &ReferenceHeaderState,
        qp: u32, oh: i32, avg: bool, avg_ty: u8,
    ) -> ResolvedCdfLoad {
        if let (Some(true), Some(p)) = (sig, pref) && p != PRIMARY_REF_NONE && usize::from(p) >= ridx.len() {
            return ResolvedCdfLoad::OutOfRangePrimary { index: p, reference_count: ridx.len() };
        }
        let (der, der2) = choose_primary_secondary_ref_frame(sig, pref, ridx, rs, qp, oh);
        let mut p = match pref { Some(PRIMARY_REF_CHOOSE) => der, Some(x) => x, None => PRIMARY_REF_NONE };
        let mut dis = disable == Some(true);
        if der == PRIMARY_REF_NONE || p == PRIMARY_REF_NONE { p = PRIMARY_REF_NONE; dis = true; }
        if p == PRIMARY_REF_NONE || dis { return ResolvedCdfLoad::Default; }
        let Some(&primary) = ridx.get(p as usize) else { return ResolvedCdfLoad::OutOfRangePrimary { index: p, reference_count: ridx.len() }; };
        let bf = if p == der { der2 } else { der };
        let blend = (avg && avg_ty == 0 && bf != PRIMARY_REF_NONE).then(|| ridx.get(bf as usize).copied()).flatten();
        ResolvedCdfLoad::LoadSlot { primary, blend }
    }
    pub fn choose_primary_secondary_ref_frame(sig: Option<bool>, pref: Option<u8>, ridx: &[u32], rs: &ReferenceHeaderState, qp: u32, oh: i32) -> (u8, u8) {
        let (mut pri, mut sec) = (RankedRef::NONE, RankedRef::NONE);
        for (i, &slot) in ridx.iter().enumerate() {
            let s = slot as usize;
            if s >= rs.active_len() { continue; }
            let Some(f) = rs.valid_facts(s) else { continue };
            let c = rs.counters[s];
            let dup = (0..s).any(|p| rs.valid_facts(p).is_some_and(RefSlotFacts::is_inter) && rs.counters[p] == c);
            if !f.is_inter() || f.order_hint == RESTRICTED_ORDER_HINT || dup { continue; }
            let cand = RankedRef::from_facts(i, f, qp);
            if cand.beats(pri, oh) { sec = pri; pri = cand; } else if cand.beats(sec, oh) { sec = cand; }
        }
        if sig == Some(true) {
            let s = pref.unwrap_or(PRIMARY_REF_NONE);
            if s == PRIMARY_REF_NONE { pri = RankedRef::NONE; sec = RankedRef::NONE; }
            else if s != pri.index { if sec.index == PRIMARY_REF_NONE || sec.index == s { sec = pri; } pri.index = s; }
        }
        (pri.index, sec.index)
    }
    fn is_ref_better(oh: i32, rd: i32, bd: i32, rr: i32, br: i32) -> bool {
        let (d0, d1) = (get_relative_dist(oh, rd).abs() - (rr << 1), get_relative_dist(oh, bd).abs() - (br << 1));
        d0 < d1 || (d0 == d1 && get_relative_dist(rd, bd) > 0)
    }
}

#[cfg(test)]
mod tests {
    use splot_core::headers::frame::{FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState};

    use super::choose_primary_secondary_ref_frame;

    fn state(entries: &[(bool, u32, u32, u32)]) -> ReferenceHeaderState {
        let mut s = ReferenceHeaderState::empty(entries.len());
        for (i, &(is_inter, counter, base_q_idx, oh)) in entries.iter().enumerate() {
            let mut f = RefSlotFacts::minimal(64, 64, oh);
            f.base_q_idx = base_q_idx;
            f.frame_type = if is_inter {
                FrameType::Inter
            } else {
                FrameType::Key
            };
            s.slots[i] = RefSlotState::Valid(f);
            s.counters[i] = counter;
        }
        s
    }

    #[test]
    fn primary_reference_choice_excludes_restricted_and_duplicate_slots() {
        let s1 = state(&[(true, 0, 100, u32::MAX), (true, 1, 110, 1)]);
        assert_eq!(
            choose_primary_secondary_ref_frame(Some(false), Some(8), &[0, 1], &s1, 100, 2),
            (1, 7)
        );

        let s2 = state(&[(false, 0, 0, 0), (true, 7, 110, 1), (true, 7, 100, 2)]);
        assert_eq!(
            choose_primary_secondary_ref_frame(Some(false), Some(8), &[1, 2], &s2, 100, 3),
            (0, 7)
        );
    }
}
