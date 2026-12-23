// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The refinement of the leaves of a searched partition tree (`leaf_refine`).

use super::*;
use crate::fast_md::{FastMdInputs, choose_leaf_shortlist};
use crate::rd::partition::recode;

/// The transform partitions of the best choice of a leaf that get a final
/// coding, those with the least trial cost.
const CODED_SPLITS: usize = 3;

/// The cheapest coding of a leaf so far and the state after it.
struct BestLeaf {
    cost: RdCost,
    choice: LeafChoice,
    after: SyntaxSnapshot,
}

/// Searches each leaf of `tree`, the searched tree at `root`, again in its
/// final partition and neighbour context, and keeps the choice that costs
/// least in a final coding. It uses the transform types that a full search of
/// the tree found.
pub(crate) fn refine_tree(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    (root, tree): (PartitionNode, &mut PartitionTree),
) -> Result<()> {
    if syntax.leaf_segment_forces_globalmv() {
        return Ok(());
    }
    if inputs.level > 0 {
        coder.types.get_or_insert_default().clear();
    }
    let mut scratch = core::mem::take(&mut coder.trial_scratch);
    scratch.leaves.clear();
    scratch.modes.clear();
    let mut trial =
        TrialCoder::with_scratch(syntax, coder, inputs.preset, lambda, inputs.motion, scratch);
    trial.reference_intra = inputs.reference_intra;
    #[cfg(feature = "search-observer")]
    trial.coder.work.swap_refinement();
    let refined = recode(&mut trial, root, tree, &mut |trial, node, choice| {
        trial.refine_leaf(node, choice, inputs)
    });
    #[cfg(feature = "search-observer")]
    trial.coder.work.swap_refinement();
    coder.trial_scratch = trial.into_scratch();
    refined.map(drop)
}

impl TrialCoder<'_, '_> {
    /// Replaces `choice` of the leaf `node` with the cheapest of the choice of
    /// the full leaf search, itself, the best of the staged list and the
    /// transform partitions of the best of those; codes it into the live
    /// state.
    fn refine_leaf(
        &mut self,
        node: PartitionNode,
        choice: &mut LeafChoice,
        inputs: &FastMdInputs<'_>,
    ) -> Result<RdCost> {
        let leaf = self.syntax.leaf(node)?;
        let start = self.save(node, None)?;
        let at = (node, &leaf, &start);
        let (cost, found) = self.evaluate_leaf(node)?;
        let mut best = BestLeaf {
            cost,
            choice: found,
            after: self.save(node, Some(&start))?,
        };
        self.code_ranked(at, &[*choice], 1, &mut best)?;
        if !leaf.is_chroma_part() {
            if self.syntax.inter_frame() {
                self.restore(&start)?;
                let (list, count) = choose_leaf_shortlist(
                    self.syntax,
                    self.coder,
                    self.lambda,
                    inputs,
                    &leaf,
                    &mut self.samples,
                )?;
                #[cfg(feature = "search-observer")]
                for &entry in &list[..count] {
                    self.coder.work.choice(Stage::Shortlisted, entry);
                }
                self.code_ranked(at, &list[..count], 1, &mut best)?;
            }
            let splits: Vec<_> = self
                .syntax
                .luma_tx_partitions(&leaf)?
                .into_iter()
                .map(|tx_partition| LeafChoice {
                    tx_partition,
                    ..best.choice
                })
                .collect();
            self.code_ranked(at, &splits, CODED_SPLITS, &mut best)?;
        }
        self.restore(&best.after)?;
        #[cfg(feature = "search-observer")]
        {
            self.coder.work.add(Metric::Refined, 1);
            self.coder
                .work
                .add(Metric::Changed, usize::from(*choice != best.choice));
        }
        *choice = best.choice;
        Ok(best.cost)
    }

    /// Codes the `keep` of `choices` with the least trial cost from `start`,
    /// and keeps the cheapest in `best`. A choice that the leaf cannot code
    /// has no part in it: a refined neighbour can take a vector away.
    fn code_ranked(
        &mut self,
        (node, leaf, start): (PartitionNode, &LeafBlock, &SyntaxSnapshot),
        choices: &[LeafChoice],
        keep: usize,
        best: &mut BestLeaf,
    ) -> Result<()> {
        let mut ranked = Vec::with_capacity(choices.len());
        for &choice in choices {
            let cost = if choices.len() > keep {
                codable(self.trial_cost(leaf, choice, ALL, start))?
            } else {
                Some(0)
            };
            ranked.extend(cost.map(|cost| (cost, choice)));
        }
        #[cfg(feature = "search-observer")]
        {
            let work = &self.coder.work;
            work.add(Metric::RankInput, choices.len());
            work.add(Metric::RankUnsupported, choices.len() - ranked.len());
            work.add(Metric::RankPruned, ranked.len().saturating_sub(keep));
        }
        ranked.sort_by_key(|&(cost, _)| cost);
        for (_, choice) in ranked.into_iter().take(keep) {
            if choice == best.choice {
                #[cfg(feature = "search-observer")]
                self.coder.work.add(Metric::RankEqual, 1);
                continue;
            }
            self.restore(start)?;
            let result = self.code_leaf(node, choice);
            #[cfg(feature = "search-observer")]
            self.coder.work.trial(Metric::RecodeTrial, choice, &result);
            let Some(cost) = codable(result)? else {
                continue;
            };
            if cost.cost(self.lambda) < best.cost.cost(self.lambda) {
                *best = BestLeaf {
                    cost,
                    choice,
                    after: self.save(node, Some(start))?,
                };
            }
        }
        Ok(())
    }
}
