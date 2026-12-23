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
    /// Whether it has a coded residual.
    coded: bool,
    after: SyntaxSnapshot,
    kept: FrameDecisions,
}

/// Searches each leaf of `tree`, the searched tree at `root`, again in its
/// final partition and neighbour context, and keeps the choice that costs
/// least in a final coding. It uses the transform types that a full search of
/// the tree found. Returns the decisions of the final coding of the tree, so
/// that the tile writer does not code it again.
pub(crate) fn refine_tree(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    (root, tree): (PartitionNode, &mut PartitionTree),
) -> Result<Option<FrameDecisions>> {
    if syntax.leaf_segment_forces_globalmv() {
        return Ok(None);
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
    trial.kept = Some(FrameDecisions::default());
    let mut coded = FrameDecisions::default();
    let refined = recode(&mut trial, root, tree, &mut |trial, node, choice| {
        let best = trial.refine_leaf(node, choice, inputs)?;
        coded.extend(best.kept);
        *choice = best.choice;
        Ok(best.cost)
    });
    coder.trial_scratch = trial.into_scratch();
    refined.map(|_| Some(coded))
}

impl TrialCoder<'_, '_> {
    /// Finds the cheapest final coding of the leaf `node` and leaves the live
    /// state after it. `choice` competes with the full leaf search, and in a
    /// luma leaf of an inter frame also with the best of the staged list. Such
    /// a leaf replaces the full search with the compounds when `intra_gate`
    /// puts the inter modes first and the leaf can code `choice`. Last come
    /// the transform partitions; they split the residual, so there an inter
    /// choice without one tries none.
    fn refine_leaf(
        &mut self,
        node: PartitionNode,
        choice: &LeafChoice,
        inputs: &FastMdInputs<'_>,
    ) -> Result<BestLeaf> {
        let leaf = self.syntax.leaf(node)?;
        let start = self.save(node, None)?;
        let at = (node, &leaf, &start);
        let luma = !leaf.is_chroma_part();
        let inter = luma && self.syntax.inter_frame();
        let full = inputs.preset.intra_gate.at(inputs.context) == u8::MAX;
        let original = if inter && !full {
            codable(self.code_leaf(node, *choice))?
        } else {
            None
        };
        let (cost, found) = if let Some(cost) = original {
            (cost, *choice)
        } else {
            self.restore(&start)?;
            self.evaluate_leaf(node)?
        };
        let mut best = BestLeaf {
            cost,
            choice: found,
            coded: self.coded,
            after: self.save(node, Some(&start))?,
            kept: core::mem::take(self.kept.get_or_insert_default()),
        };
        if full || !inter {
            self.code_ranked(at, &[*choice], 1, &mut best)?;
        }
        if inter {
            self.restore(&start)?;
            let (list, count) = choose_leaf_shortlist(
                self.syntax,
                self.coder,
                self.lambda,
                inputs,
                &leaf,
                &mut self.samples,
            )?;
            self.restore(&start)?;
            let mut choices = if full {
                Vec::new()
            } else {
                self.best_compounds(&leaf)?
            };
            choices.extend_from_slice(&list[..count]);
            self.code_ranked(at, &choices, 1, &mut best)?;
        }
        if luma && (full || best.coded || best.choice.inter.is_none()) {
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
        Ok(best)
    }

    /// The compounds of `leaf` that remain after the prediction cost stage,
    /// from one motion search in each reference.
    fn best_compounds(&mut self, leaf: &LeafBlock) -> Result<Vec<LeafChoice>> {
        if self.compound_motion(leaf)?.is_none() {
            return Ok(Vec::new());
        }
        let (all_mvs, allowed, searches) = self.search_references(leaf)?;
        let searched = all_mvs
            .iter()
            .enumerate()
            .map(|reference| self.search_reference(leaf, reference, searches))
            .collect::<Result<Vec<_>>>()?;
        self.scored.clear();
        let compounds = self.compound_candidates(leaf, &searched, allowed)?;
        self.mds0(leaf, compounds)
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
        ranked.sort_by_key(|&(cost, _)| cost);
        for (_, choice) in ranked.into_iter().take(keep) {
            if choice == best.choice {
                continue;
            }
            self.restore(start)?;
            let result = self.code_leaf(node, choice);
            let Some(cost) = codable(result)? else {
                continue;
            };
            if cost.cost(self.lambda) < best.cost.cost(self.lambda) {
                *best = BestLeaf {
                    cost,
                    choice,
                    coded: self.coded,
                    after: self.save(node, Some(start))?,
                    kept: core::mem::take(self.kept.get_or_insert_default()),
                };
            }
        }
        Ok(())
    }
}
