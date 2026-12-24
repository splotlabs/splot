// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distortions that the candidates of one block share.

use splot_recon::InterpolationFilter;

use crate::encoder_syntax::{IntraTileSyntax, MotionVector};
use crate::motion_search::MotionSearch;
use crate::tile_writer::Result;

type Rect = (usize, usize, usize, usize);
/// A list reference and its vector.
type List = (usize, MotionVector);

/// The distortions of the plain inter predictions of one luma block. Candidates
/// with the same references and vectors measure them once.
pub(super) struct BlockCosts<'a> {
    motion: &'a MotionSearch,
    block: Rect,
    sads: Recent<List, 8>,
    satds: Recent<(List, Option<List>), 16>,
}

impl<'a> BlockCosts<'a> {
    pub(super) fn new(motion: &'a MotionSearch, block: Rect) -> Self {
        Self {
            motion,
            block,
            sads: Recent::default(),
            satds: Recent::default(),
        }
    }

    /// [`MotionSearch::mv_sad`] of the block.
    pub(super) fn sad(&mut self, syntax: &IntraTileSyntax, list: List) -> Result<u64> {
        let (reference, mv) = list;
        self.sads.get(list, || {
            self.motion.mv_sad(syntax, reference, self.block, mv)
        })
    }

    /// The SATD of the prediction from one list.
    pub(super) fn satd(&mut self, syntax: &IntraTileSyntax, list: List) -> Result<u64> {
        let (motion, block) = (self.motion, self.block);
        self.satds.get((list, None), || {
            let whole = motion.integer_satd(list.0, block, list.1);
            whole.map_or_else(
                || motion.prediction_satd(syntax, &[list], InterpolationFilter::EightTap, block),
                Ok,
            )
        })
    }

    /// The SATD of the average prediction from two lists.
    pub(super) fn average_satd(
        &mut self,
        syntax: &IntraTileSyntax,
        lists: [List; 2],
    ) -> Result<u64> {
        self.satds.get((lists[0], Some(lists[1])), || {
            let filter = InterpolationFilter::EightTap;
            self.motion
                .prediction_satd(syntax, &lists, filter, self.block)
        })
    }
}

/// The last `N` measured costs and their keys.
struct Recent<K, const N: usize> {
    costs: [Option<(K, u64)>; N],
    next: usize,
}

impl<K: Copy, const N: usize> Default for Recent<K, N> {
    fn default() -> Self {
        Self {
            costs: [None; N],
            next: 0,
        }
    }
}

impl<K: Copy + PartialEq, const N: usize> Recent<K, N> {
    fn get(&mut self, key: K, measure: impl FnOnce() -> Result<u64>) -> Result<u64> {
        let mut known = self.costs.iter().map_while(|entry| entry.as_ref());
        if let Some(&(_, cost)) = known.find(|(known, _)| *known == key) {
            return Ok(cost);
        }
        let cost = measure()?;
        self.costs[self.next] = Some((key, cost));
        self.next = (self.next + 1) % N;
        Ok(cost)
    }
}

#[cfg(test)]
mod tests {
    use super::Recent;

    #[test]
    fn recent_measures_a_known_key_once_and_drops_the_oldest() {
        let mut recent = Recent::<u64, 2>::default();
        let measured = [1, 1, 2, 1, 3, 2, 1].map(|key| {
            let mut calls = 0;
            let cost = recent.get(key, || {
                calls += 1;
                Ok(10 * key)
            });
            assert_eq!(cost.unwrap(), 10 * key);
            calls
        });
        assert_eq!(measured, [1, 0, 1, 0, 1, 0, 1]);
    }
}
