// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Re-entrancy-safe access to thread-local reusable scratch storage.

use std::any::Any;
use std::cell::RefCell;
use std::thread::LocalKey;

pub(crate) trait PooledVec: Any + Send {
    fn is_empty_capacity(&self) -> bool;
}
impl<T: Send + 'static> PooledVec for Vec<T> {
    fn is_empty_capacity(&self) -> bool {
        self.capacity() == 0
    }
}
pub(crate) type ReusableVecs = Vec<Box<dyn PooledVec>>;
thread_local! {
    static POOLED_VECS: RefCell<ReusableVecs> = const { RefCell::new(Vec::new()) };
}
pub(crate) fn take_pooled_vec<T: Send + 'static>(cells: usize) -> Vec<T> {
    POOLED_VECS
        .try_with(|slots| {
            slots
                .borrow_mut()
                .iter_mut()
                .filter_map(|slot| (slot.as_mut() as &mut dyn Any).downcast_mut::<Vec<T>>())
                .filter(|spare| spare.capacity() > 0)
                .min_by_key(|spare| match spare.capacity() {
                    c if c >= cells && c / 2 <= cells => (0, c),
                    c if c < cells => (1, usize::MAX - c),
                    c => (2, c),
                })
                .map(core::mem::take)
                .unwrap_or_default()
        })
        .unwrap_or_default()
}
pub(crate) fn recycle_pooled_vec<T: Send + 'static>(mut cells: Vec<T>) {
    if cells.capacity() == 0 {
        return;
    }
    cells.clear();
    let _ = POOLED_VECS.try_with(|slots| recycle_reusable_vec(slots, &mut cells));
}
pub(crate) fn take_reusable_vec<T: Send + 'static>(cell: &RefCell<ReusableVecs>) -> Vec<T> {
    let mut samples = Vec::new();
    if let Some(cached) = cell.borrow_mut().iter_mut().find_map(|slot| {
        (slot.as_mut() as &mut dyn Any)
            .downcast_mut::<Vec<T>>()
            .filter(|s| s.capacity() > 0)
    }) {
        std::mem::swap(&mut samples, cached);
    }
    samples
}
pub(crate) fn recycle_reusable_vec<T: Send + 'static>(
    cell: &RefCell<ReusableVecs>,
    samples: &mut Vec<T>,
) {
    if samples.capacity() == 0 {
        return;
    }
    let mut slots = cell.borrow_mut();
    if let Some(cached) = slots.iter_mut().find_map(|slot| {
        (slot.as_mut() as &mut dyn Any)
            .downcast_mut::<Vec<T>>()
            .filter(|s| s.capacity() == 0)
    }) {
        std::mem::swap(samples, cached);
    } else if let Some(slot) = slots.iter_mut().find(|slot| slot.is_empty_capacity()) {
        *slot = Box::new(std::mem::take(samples));
    } else {
        slots.push(Box::new(std::mem::take(samples)));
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
            recycle_pooled_vec(Vec::<u16>::with_capacity(capacity));
        }
        take_pooled_vec::<u16>(cells).capacity()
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
    fn drained_tombstone_slots_are_reclaimed_by_other_types() {
        let reused_capacity = std::thread::spawn(|| {
            for _ in 0..64 {
                recycle_pooled_vec(Vec::<u16>::with_capacity(64));
            }
            for _ in 0..64 {
                assert!(take_pooled_vec::<u16>(64).capacity() >= 64);
            }
            recycle_pooled_vec(Vec::<u32>::with_capacity(128));
            take_pooled_vec::<u32>(128).capacity()
        })
        .join()
        .unwrap_or(0);
        assert_eq!(reused_capacity, 128);
    }
}
