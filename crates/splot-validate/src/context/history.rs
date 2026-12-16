// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded histories, which keep the state of a long stream constant.

use std::collections::{BTreeSet, VecDeque};

/// The most earlier events with which a rule compares a new one.
pub(super) const HISTORY_LIMIT: usize = 1024;
/// The most recent keys of which [`Reported`] always knows that they are not new.
const REPORTED_LIMIT: usize = 8192;

/// Adds `entry` and removes the oldest entry after the first `pinned` ones at the limit.
pub(super) fn push_recent<T>(history: &mut VecDeque<T>, pinned: usize, entry: T) {
    if history.len() >= HISTORY_LIMIT {
        history.remove(pinned);
    }
    history.push_back(entry);
}

/// The keys of the checks that ran. It forgets a key only after many newer ones.
#[derive(Debug)]
pub(super) struct Reported<T> {
    recent: BTreeSet<T>,
    older: BTreeSet<T>,
}

impl<T> Default for Reported<T> {
    fn default() -> Self {
        Self {
            recent: BTreeSet::new(),
            older: BTreeSet::new(),
        }
    }
}

impl<T: Ord> Reported<T> {
    /// Whether the key is new. A known key becomes a recent one.
    pub(super) fn insert(&mut self, key: T) -> bool {
        if self.recent.contains(&key) {
            return false;
        }
        let new = !self.older.remove(&key);
        if self.recent.len() >= REPORTED_LIMIT {
            self.older = core::mem::take(&mut self.recent);
        }
        self.recent.insert(key);
        new
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&T) -> bool) {
        self.recent.retain(&keep);
        self.older.retain(&keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_in_use_stays_known_and_the_storage_is_bounded() {
        let mut reported = Reported::default();
        assert!(reported.insert(0));
        for key in 1..5 * REPORTED_LIMIT {
            assert!(reported.insert(key));
            assert!(!reported.insert(0));
        }
        assert!(reported.recent.len() + reported.older.len() <= 2 * REPORTED_LIMIT);
        assert!(reported.insert(1));
        reported.retain(|key| *key != 0);
        assert!(reported.insert(0));
    }

    #[test]
    fn a_history_keeps_the_pinned_and_the_newest_entries() {
        let mut history = VecDeque::new();
        for entry in 0..HISTORY_LIMIT + 2 {
            push_recent(&mut history, 1, entry);
        }
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!((history[0], history[1]), (0, 3));
    }
}
