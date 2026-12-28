// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the searches of a superblock found, by the place in the serial order of the search.

use core::hash::Hash;
use core::ops::Range;
use std::collections::BTreeMap;

use crate::fast_hash::FastMap;

/// Values by key, each with the place that found it.
#[derive(Debug)]
pub(crate) struct Placed<K, V> {
    values: FastMap<K, Vec<(u128, V)>>,
    keys: BTreeMap<u128, Vec<K>>,
}

impl<K, V> Default for Placed<K, V> {
    fn default() -> Self {
        Self {
            values: FastMap::default(),
            keys: BTreeMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash, V> Placed<K, V> {
    pub(crate) fn insert(&mut self, place: u128, key: K, value: V) {
        self.values.entry(key).or_default().push((place, value));
        self.keys.entry(place).or_default().push(key);
    }

    pub(crate) fn all(&self, key: K) -> impl Iterator<Item = &V> {
        self.values.get(&key).into_iter().flatten().map(|(_, v)| v)
    }

    /// The `wanted` value of `key` from the last place before `place`.
    pub(crate) fn last_before(
        &self,
        place: u128,
        key: K,
        wanted: impl Fn(&V) -> bool,
    ) -> Option<&V> {
        let values = self.values.get(&key)?.iter();
        let before = values.filter(|(at, value)| *at < place && wanted(value));
        before.max_by_key(|(at, _)| *at).map(|(_, value)| value)
    }

    /// Drops the values from the places `range`.
    pub(crate) fn drop_places(&mut self, range: &Range<u128>) {
        while let Some((&place, _)) = self.keys.range(range.clone()).next() {
            for key in self.keys.remove(&place).unwrap_or_default() {
                if let Some(values) = self.values.get_mut(&key) {
                    values.retain(|(at, _)| *at != place);
                }
            }
        }
    }
}
