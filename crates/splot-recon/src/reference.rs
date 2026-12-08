// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Immutable reference-frame storage.

use core::{iter::Enumerate, slice::Iter};

use crate::{ReconError, Result};

/// Zero-based reference-frame slot index.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ReferenceSlot(usize);

impl ReferenceSlot {
    /// Maximum reference slot count supported by this source-backed model.
    pub const MAX_SLOTS: usize = 16;

    /// Creates a reference slot after validating it against `Self::MAX_SLOTS`.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub const fn new(index: usize) -> Result<Self> {
        if index < Self::MAX_SLOTS {
            Ok(Self(index))
        } else {
            Err(ReconError::InvalidReferenceSlotIndex {
                index,
                max_slots: Self::MAX_SLOTS,
            })
        }
    }

    /// Returns the zero-based slot index.
    pub const fn index(self) -> usize {
        self.0
    }
}

/// Fixed-capacity store of immutable frame payloads in reference slots.
#[derive(Debug, Eq, PartialEq)]
pub struct ReferenceFrameStore<F> {
    slots: splot_core::tile::InlineVec<Option<F>, { ReferenceSlot::MAX_SLOTS }>,
}

impl<F> ReferenceFrameStore<F> {
    /// Creates an empty reference-frame store with `capacity` slots.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn with_capacity(capacity: usize) -> Result<Self> {
        if capacity == 0 || capacity > ReferenceSlot::MAX_SLOTS {
            return Err(ReconError::InvalidReferenceStoreCapacity {
                capacity,
                max_slots: ReferenceSlot::MAX_SLOTS,
            });
        }

        let mut slots = splot_core::tile::InlineVec::default();
        for _ in 0..capacity {
            slots
                .push(None)
                .ok_or(ReconError::InvalidReferenceStoreCapacity {
                    capacity,
                    max_slots: ReferenceSlot::MAX_SLOTS,
                })?;
        }
        Ok(Self { slots })
    }

    /// Returns the fixed slot capacity.
    pub const fn capacity(&self) -> usize {
        let (_, len) = self.slots.as_array();
        len
    }

    /// Returns the number of occupied slots.
    pub const fn occupied(&self) -> usize {
        let (slots, len) = self.slots.as_array();
        let mut occupied = 0;
        let mut index = 0;
        while index < len {
            if slots[index].is_some() {
                occupied += 1;
            }
            index += 1;
        }
        occupied
    }

    /// Returns whether no slots are occupied.
    pub const fn is_empty(&self) -> bool {
        self.occupied() == 0
    }

    /// Returns whether `slot` is inside this store's fixed capacity.
    pub fn contains_slot(&self, slot: ReferenceSlot) -> bool {
        slot.index() < self.capacity()
    }

    /// Returns the immutable frame stored in `slot`, if occupied.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn get(&self, slot: ReferenceSlot) -> Result<Option<&F>> {
        self.ensure_slot(slot)?;
        Ok(self.slots[slot.index()].as_ref())
    }

    /// Stores `frame` in `slot`, returning the previous frame if the slot was occupied.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn put(&mut self, slot: ReferenceSlot, frame: F) -> Result<Option<F>> {
        self.ensure_slot(slot)?;
        Ok(self.slots[slot.index()].replace(frame))
    }

    /// Clears `slot`, returning the stored frame if the slot was occupied.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn take(&mut self, slot: ReferenceSlot) -> Result<Option<F>> {
        self.ensure_slot(slot)?;
        Ok(self.slots[slot.index()].take())
    }

    /// Clears every occupied slot without changing capacity.
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
    }

    /// Iterates over occupied entries in ascending slot order.
    pub fn entries(&self) -> ReferenceFrameEntries<'_, F> {
        ReferenceFrameEntries {
            inner: self.slots.iter().enumerate(),
        }
    }

    fn ensure_slot(&self, slot: ReferenceSlot) -> Result<()> {
        if self.contains_slot(slot) {
            Ok(())
        } else {
            Err(ReconError::ReferenceSlotOutOfBounds {
                slot,
                capacity: self.capacity(),
            })
        }
    }
}

/// Immutable occupied reference-frame store entry.
#[derive(Clone, Copy, Debug)]
pub struct ReferenceFrameEntry<'a, F> {
    slot: ReferenceSlot,
    frame: &'a F,
}

impl<'a, F> ReferenceFrameEntry<'a, F> {
    /// Returns the occupied reference slot.
    pub const fn slot(&self) -> ReferenceSlot {
        self.slot
    }

    /// Returns the immutable frame payload in the slot.
    pub const fn frame(&self) -> &'a F {
        self.frame
    }
}

/// Iterator over occupied reference-frame entries in ascending slot order.
#[derive(Clone, Debug)]
pub struct ReferenceFrameEntries<'a, F> {
    inner: Enumerate<Iter<'a, Option<F>>>,
}

impl<'a, F> Iterator for ReferenceFrameEntries<'a, F> {
    type Item = ReferenceFrameEntry<'a, F>;

    fn next(&mut self) -> Option<Self::Item> {
        for (index, frame) in self.inner.by_ref() {
            if let Some(frame) = frame.as_ref() {
                return Some(ReferenceFrameEntry {
                    slot: ReferenceSlot(index),
                    frame,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, Plane,
        PlaneRect, PlaneSize, SharedFrame,
    };

    fn frame(idx: u64, sample: u8) -> DecodedFrame<u8> {
        let (ls, lr, cs, cr) = (
            PlaneSize::new(2, 2).unwrap(),
            PlaneRect::new(0, 0, 2, 2).unwrap(),
            PlaneSize::new(1, 1).unwrap(),
            PlaneRect::new(0, 0, 1, 1).unwrap(),
        );
        DecodedFrame::try_new(
            DecodedFrameInfo::new(
                OutputIndex::new(idx),
                BitDepth::Eight,
                PixelFormat::Yuv420,
                ls,
                lr,
            )
            .unwrap(),
            FramePlanes::new(
                Plane::from_vec(ls, 2, lr, vec![sample; 4]).unwrap(),
                Some(Plane::from_vec(cs, 1, cr, vec![sample.wrapping_add(1)]).unwrap()),
                Some(Plane::from_vec(cs, 1, cr, vec![sample.wrapping_add(2)]).unwrap()),
            ),
        )
        .unwrap()
    }

    #[test]
    fn reference_store_slots_operations_and_shared_frames() {
        assert_eq!(
            (
                ReferenceSlot::new(0).unwrap().index(),
                ReferenceSlot::new(15).unwrap().index()
            ),
            (0, 15)
        );
        assert!(matches!(
            ReferenceSlot::new(16),
            Err(ReconError::InvalidReferenceSlotIndex {
                index: 16,
                max_slots: 16
            })
        ));
        for bad in [0, 17] {
            assert!(
                matches!(ReferenceFrameStore::<u8>::with_capacity(bad), Err(ReconError::InvalidReferenceStoreCapacity { capacity, max_slots: 16 }) if capacity == bad)
            );
        }

        let mut max_store = ReferenceFrameStore::with_capacity(ReferenceSlot::MAX_SLOTS).unwrap();
        let edge = ReferenceSlot::new(15).unwrap();
        assert!(max_store.contains_slot(edge) && max_store.is_empty());
        assert!(max_store.put(edge, frame(15, 15)).unwrap().is_none());
        assert_eq!(
            (
                max_store.occupied(),
                max_store.get(edge).unwrap().unwrap().output_index().get()
            ),
            (1, 15)
        );
        assert_eq!(
            max_store.take(edge).unwrap().unwrap().output_index().get(),
            15
        );
        assert!(max_store.is_empty());

        let mut raw = ReferenceFrameStore::<u8>::with_capacity(1).unwrap();
        let s0 = ReferenceSlot::new(0).unwrap();
        assert!(raw.put(s0, 42).unwrap().is_none());
        assert_eq!(
            (
                raw.get(s0).unwrap().copied(),
                raw.entries().next().unwrap().frame()
            ),
            (Some(42), &42)
        );

        let mut store = ReferenceFrameStore::with_capacity(2).unwrap();
        let (s1, oob) = (
            ReferenceSlot::new(1).unwrap(),
            ReferenceSlot::new(2).unwrap(),
        );
        assert!(!store.contains_slot(oob) && store.take(s0).unwrap().is_none());
        assert!(store.put(s0, frame(9, 9)).unwrap().is_none());
        assert!(
            matches!(store.get(oob), Err(ReconError::ReferenceSlotOutOfBounds { slot, capacity: 2 }) if slot == oob)
        );
        assert!(
            matches!(store.put(oob, frame(0, 3)), Err(ReconError::ReferenceSlotOutOfBounds { slot, capacity: 2 }) if slot == oob)
        );
        assert!(
            matches!(store.take(oob), Err(ReconError::ReferenceSlotOutOfBounds { slot, capacity: 2 }) if slot == oob)
        );
        assert_eq!(
            store
                .put(s0, frame(10, 1))
                .unwrap()
                .unwrap()
                .output_index()
                .get(),
            9
        );
        store.put(s1, frame(30, 3)).unwrap();
        assert_eq!(
            store
                .entries()
                .map(|e| (e.slot().index(), e.frame().output_index().get()))
                .collect::<Vec<_>>(),
            vec![(0, 10), (1, 30)]
        );
        store.clear();
        assert_eq!(
            (store.capacity(), store.occupied(), store.entries().count()),
            (2, 0, 0)
        );

        let mut shared_store = ReferenceFrameStore::with_capacity(2).unwrap();
        let shared = SharedFrame::new(frame(4, 41));
        shared_store.put(s0, shared.share()).unwrap();
        shared_store.put(s1, shared.share()).unwrap();
        assert_eq!(shared.handle_count(), 3);
        assert_eq!(
            shared_store
                .get(s0)
                .unwrap()
                .unwrap()
                .get()
                .y()
                .samples()
                .as_ptr(),
            shared_store
                .get(s1)
                .unwrap()
                .unwrap()
                .get()
                .y()
                .samples()
                .as_ptr()
        );
    }
}
