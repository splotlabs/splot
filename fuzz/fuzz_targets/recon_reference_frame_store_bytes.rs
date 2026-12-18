// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_fuzz::FuzzInput;
use splot_recon::{ReconError, ReferenceFrameStore, ReferenceSlot};

type Meta = (u16, u8, [u8; 4]);

fn reset_store(cap: usize) -> (Option<ReferenceFrameStore<Meta>>, Vec<Option<Meta>>) {
    let store = ReferenceFrameStore::with_capacity(cap).ok();
    let oracle = store
        .as_ref()
        .map_or_else(Vec::new, |s| vec![None; s.capacity()]);
    (store, oracle)
}

fn check_oob(res: Result<(), ReconError>, raw: usize, slot: ReferenceSlot, len: usize) {
    match res {
        Ok(()) => {}
        Err(ReconError::ReferenceSlotOutOfBounds { slot: s, capacity }) => {
            assert!(raw >= len && s == slot && capacity == len);
        }
        Err(e) => panic!("slot op error: {e:?}"),
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = FuzzInput::new(data);
    assert_eq!(ReferenceSlot::MAX_SLOTS, 16);
    (0..=20).for_each(assert_slot);
    let cap = input.bounded(32);
    match ReferenceFrameStore::<Meta>::with_capacity(cap) {
        Ok(st) => assert!(
            (1..=16).contains(&cap)
                && st.capacity() == cap
                && st.is_empty()
                && st.entries().count() == 0
        ),
        Err(ReconError::InvalidReferenceStoreCapacity {
            capacity,
            max_slots,
        }) => assert!((cap == 0 || cap > 16) && capacity == cap && max_slots == 16),
        Err(e) => panic!("unexpected capacity error: {e:?}"),
    }
    let (mut store, mut oracle) = reset_store(cap);
    let read_meta =
        |i: &mut FuzzInput<'_>| (i.word(), i.byte(), [i.byte(), i.byte(), i.byte(), i.byte()]);
    for _ in 0..input.range1(64) {
        match input.byte() % 8 {
            0 => (store, oracle) = reset_store(input.bounded(32)),
            1 => assert_slot(input.bounded(20)),
            2 => check_get(store.as_ref(), &oracle, input.bounded(20)),
            3 => {
                let (raw, m) = (input.bounded(20), read_meta(&mut input));
                if let (Ok(slot), Some(st)) = (ReferenceSlot::new(raw), store.as_mut()) {
                    let res = st.put(slot, m).map(|prev| {
                        assert!(raw < oracle.len() && prev == oracle[raw]);
                        oracle[raw] = Some(m);
                    });
                    check_oob(res, raw, slot, oracle.len());
                }
            }
            4 => {
                let raw = input.bounded(20);
                if let (Ok(slot), Some(st)) = (ReferenceSlot::new(raw), store.as_mut()) {
                    let res = st
                        .take(slot)
                        .map(|prev| assert!(raw < oracle.len() && prev == oracle[raw].take()));
                    check_oob(res, raw, slot, oracle.len());
                }
            }
            5 => {
                if let Some(st) = store.as_mut() {
                    st.clear();
                    oracle.fill(None);
                }
            }
            6 => {
                let (mask, base) = (input.u32_le(), read_meta(&mut input));
                if let Some(st) = store.as_mut() {
                    for s in (0..16).filter(|s| mask & (1 << s) != 0) {
                        let m = (
                            base.0.wrapping_add(s as u16),
                            base.1.wrapping_add(s as u8),
                            base.2.map(|b| b.wrapping_add(s as u8)),
                        );
                        if let Ok(slot) = ReferenceSlot::new(s)
                            && let Ok(prev) = st.put(slot, m)
                        {
                            assert_eq!(prev, oracle[s]);
                            oracle[s] = Some(m);
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(st) = store.as_ref() {
            let occ = oracle.iter().filter(|x| x.is_some()).count();
            assert!(
                st.capacity() == oracle.len()
                    && st.occupied() == occ
                    && st.is_empty() == (occ == 0)
            );
            let got: Vec<_> = st
                .entries()
                .map(|e| (e.slot().index(), *e.frame()))
                .collect();
            let want: Vec<_> = oracle
                .iter()
                .enumerate()
                .filter_map(|(i, m)| m.map(|m| (i, m)))
                .collect();
            assert_eq!(got, want);
            (0..=16).for_each(|s| check_get(Some(st), &oracle, s));
        }
    }
});

fn assert_slot(raw: usize) {
    match ReferenceSlot::new(raw) {
        Ok(slot) => assert!(raw < 16 && slot.index() == raw),
        Err(ReconError::InvalidReferenceSlotIndex { index, max_slots }) => {
            assert!(raw >= 16 && index == raw && max_slots == 16)
        }
        Err(e) => panic!("slot error: {e:?}"),
    }
}

fn check_get(store: Option<&ReferenceFrameStore<Meta>>, oracle: &[Option<Meta>], raw: usize) {
    let (Ok(slot), Some(st)) = (ReferenceSlot::new(raw), store) else {
        return;
    };
    assert_eq!(st.contains_slot(slot), raw < oracle.len());
    let res = st
        .get(slot)
        .map(|f| assert!(raw < oracle.len() && f.copied() == oracle[raw]));
    check_oob(res, raw, slot, oracle.len());
}
