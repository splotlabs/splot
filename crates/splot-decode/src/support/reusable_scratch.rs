// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Re-entrancy-safe access to thread-local reusable scratch storage.

use std::cell::{Cell, RefCell};
use std::thread::LocalKey;

use crate::bitstream::tile_payload::intra_joint_modes::{CollocatedLuma, IntraFacts, LumaPalette};
use crate::prediction::inter::find_mv_stack::{LeafRecord, StoredTemporalCell};

pub(crate) trait PooledSlot: Sized + 'static {
    fn with_pool<R>(f: impl FnOnce(&mut Vec<Vec<Self>>) -> R) -> Option<R>;
}

macro_rules! pooled_slots {
    ($($ty:ty),* $(,)?) => {$(
        impl PooledSlot for $ty {
            fn with_pool<R>(f: impl FnOnce(&mut Vec<Vec<Self>>) -> R) -> Option<R> {
                thread_local! { static POOL: Cell<Vec<Vec<$ty>>> = const { Cell::new(Vec::new()) }; }
                POOL.try_with(|slots| {
                    let mut vecs = slots.take();
                    let out = f(&mut vecs);
                    slots.set(vecs);
                    out
                }).ok()
            }
        }
    )*};
}

pooled_slots!(
    u8,
    u32,
    [i32; 2],
    [i32; 6],
    StoredTemporalCell,
    IntraFacts,
    LumaPalette,
    CollocatedLuma,
    LeafRecord
);

fn pick_nearest<T>(slots: &mut Vec<Vec<T>>, cells: usize) -> Vec<T> {
    let Some(idx) = slots
        .iter()
        .enumerate()
        .min_by_key(|(_, spare)| match spare.capacity() {
            c if c >= cells && c / 2 <= cells => (0, c),
            c if c < cells => (1, usize::MAX - c),
            c => (2, c),
        })
        .map(|(idx, _)| idx)
    else {
        return Vec::new();
    };
    slots.swap_remove(idx)
}

pub(crate) fn take_pooled_vec<T: PooledSlot>(cells: usize) -> Vec<T> {
    T::with_pool(|slots| pick_nearest(slots, cells)).unwrap_or_default()
}

pub(crate) fn recycle_pooled_vec<T: PooledSlot>(mut cells: Vec<T>) {
    if cells.capacity() != 0 {
        cells.clear();
        let _ = T::with_pool(|slots| slots.push(cells));
    }
}

#[inline]
pub(crate) fn with_reusable_scratch<T: Default, R>(
    scratch: &'static LocalKey<RefCell<T>>,
    f: impl FnOnce(&mut T) -> R,
) -> R {
    scratch.with(|slot| {
        if let Ok(mut value) = slot.try_borrow_mut() {
            return f(&mut value);
        }
        f(&mut T::default())
    })
}

#[cfg(test)]
mod tests {
    use super::{recycle_pooled_vec, take_pooled_vec};
    fn spare_capacity(spares: &[usize], cells: usize) -> usize {
        for &capacity in spares {
            recycle_pooled_vec(Vec::<u8>::with_capacity(capacity));
        }
        take_pooled_vec::<u8>(cells).capacity()
    }
    #[test]
    fn a_spare_more_than_twice_the_request_is_taken_last() {
        let pick = |spares: &'static [usize], cells| {
            std::thread::spawn(move || spare_capacity(spares, cells))
                .join()
                .unwrap_or(0)
        };
        assert_eq!(pick(&[1000, 100], 90), 100);
        assert_eq!(pick(&[1000, 50], 100), 50);
        assert_eq!(pick(&[1000], 100), 1000);
        assert_eq!(pick(&[1000, 100], 600), 1000);
    }
    #[test]
    fn typed_pools_isolate_types_and_reuse_drained_slots() {
        let ok = std::thread::spawn(|| {
            (0..64).for_each(|_| recycle_pooled_vec(Vec::<u8>::with_capacity(64)));
            assert_eq!(take_pooled_vec::<u32>(64).capacity(), 0);
            (0..64).for_each(|_| assert!(take_pooled_vec::<u8>(64).capacity() >= 64));
            assert_eq!(take_pooled_vec::<u8>(64).capacity(), 0);
            assert_eq!(spare_capacity(&[96], 64), 96);
            recycle_pooled_vec(Vec::<u32>::with_capacity(128));
            take_pooled_vec::<u32>(128).capacity() == 128
        });
        assert!(ok.join().unwrap_or(false));
    }
}
