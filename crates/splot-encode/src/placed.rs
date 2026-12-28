// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What the searches of a superblock found, by the place in the serial order of the search.

use core::hash::Hash;
use core::ops::Range;
use std::collections::BTreeMap;

use crate::fast_hash::FastMap;

/// The values of a key, each with its place. Few keys have more than the first.
type Values<V> = (Option<(u128, V)>, Vec<(u128, V)>);

/// Values by key, each with the place that found it.
#[derive(Debug)]
pub(crate) struct Placed<K, V> {
    values: FastMap<K, Values<V>>,
    /// The keys by place and the number of the insertion.
    keys: BTreeMap<(u128, usize), K>,
    inserted: usize,
}

impl<K, V> Default for Placed<K, V> {
    fn default() -> Self {
        Self {
            values: FastMap::default(),
            keys: BTreeMap::new(),
            inserted: 0,
        }
    }
}

impl<K: Copy + Eq + Hash, V> Placed<K, V> {
    pub(crate) fn insert(&mut self, place: u128, key: K, value: V) {
        let (first, others) = self.values.entry(key).or_default();
        match first {
            Some(_) => others.push((place, value)),
            None => *first = Some((place, value)),
        }
        self.inserted += 1;
        self.keys.insert((place, self.inserted), key);
    }

    /// The values of `key`, each with its place.
    pub(crate) fn all(&self, key: K) -> impl Iterator<Item = &(u128, V)> {
        let values = self.values.get(&key).into_iter();
        values.flat_map(|(first, others)| first.iter().chain(others))
    }

    /// The value of `key` from the last place before `place`.
    pub(crate) fn last_before(&self, place: u128, key: K) -> Option<&V> {
        let before = self.all(key).filter(|(at, _)| *at < place);
        before.max_by_key(|(at, _)| *at).map(|(_, value)| value)
    }

    /// Drops the values from the places `range`.
    pub(crate) fn drop_places(&mut self, range: &Range<u128>) {
        let places = (range.start, 0)..(range.end, 0);
        for ((place, _), key) in self.keys.extract_if(places, |_, _| true) {
            if let Some((first, others)) = self.values.get_mut(&key) {
                others.retain(|(at, _)| *at != place);
                if first.as_ref().is_some_and(|(at, _)| *at == place) {
                    *first = (!others.is_empty()).then(|| others.remove(0));
                }
            }
        }
    }
}
