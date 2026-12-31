// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The refinement of the leaves of a searched partition tree (`leaf_refine`).

use super::*;
use crate::fast_md::{FastMdInputs, choose_leaf_shortlist};
use crate::preset::LeafRefine;
use crate::rd::partition::recode;

/// The transform partitions of the best choice of a leaf that get a final
/// coding, those with the least trial cost.
const CODED_SPLITS: usize = 3;

/// The same for [`LeafRefine::Splits`], and the largest trial cost that gets a
/// final coding, in percent of the trial cost of the choice of the leaf.
const LIGHT_SPLITS: (usize, u128) = (2, 105);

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
/// that the tile writer does not code it again; `None` leaves the tree as it
/// is, such as a lossless one without transform partitions to try.
pub(crate) fn refine_tree(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    (root, tree): (PartitionNode, &mut PartitionTree),
) -> Result<Option<FrameDecisions>> {
    let splits = inputs.preset.leaf_refine.at(inputs.context) == LeafRefine::Splits;
    if syntax.leaf_segment_forces_globalmv() || (splits && coder.lossless) {
        return Ok(None);
    }
    if inputs.level > 0 {
        coder.types.get_or_insert_default().clear()?;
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
        let leaf = trial.syntax.leaf(node)?;
        let refine = |trial: &mut TrialCoder| trial.refine_leaf(node, choice, inputs);
        let best = trial.at_leaf_lambda(&leaf, refine, |best| &mut best.cost)?;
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
    /// puts the inter modes first and the leaf can code `choice`, and searches
    /// all intra modes only after an intra mode won. Last come
    /// the transform partitions; they split the residual, so there an inter
    /// choice without one tries none. [`LeafRefine::Splits`] tries only the
    /// transform partitions of a `choice` with a residual.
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
        let light = inputs.preset.leaf_refine.at(inputs.context) == LeafRefine::Splits;
        let inter = luma && self.syntax.inter_frame() && !light;
        let full = inputs.preset.intra_gate.at(inputs.context) == u8::MAX && !light;
        let original = if light || (inter && !full) {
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
            self.code_ranked(at, &[*choice], (1, None), &mut best)?;
        }
        if inter {
            self.restore(&start)?;
            let (list, count) =
                choose_leaf_shortlist(self.syntax, self.coder, self.lambda, inputs, &leaf)?;
            self.restore(&start)?;
            let mut choices = if full {
                Vec::new()
            } else {
                self.best_compounds(&leaf)?
            };
            choices.extend_from_slice(&list[..count]);
            self.code_ranked(at, &choices, (1, None), &mut best)?;
            if !full && best.choice.inter_pred().is_none() {
                self.restore(&start)?;
                let intra = self.intra_choice(node, &leaf, &start, None, None)?;
                self.code_ranked(at, intra.as_slice(), (1, None), &mut best)?;
            }
        }
        if luma && (full || best.coded || (best.choice.inter_pred().is_none() && !light)) {
            let splits: Vec<_> = self
                .syntax
                .luma_tx_partitions(&leaf)?
                .into_iter()
                .map(|tx_partition| LeafChoice {
                    tx_partition,
                    ..best.choice
                })
                .collect();
            let keep = if light {
                (LIGHT_SPLITS.0, Some(LIGHT_SPLITS.1))
            } else {
                (CODED_SPLITS, None)
            };
            self.code_ranked(at, &splits, keep, &mut best)?;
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
    /// and keeps the cheapest in `best`. A `margin` drops the choices above
    /// this percentage of the trial cost of `best`, which is one of `choices`.
    /// A choice that the leaf cannot code has no part in it: a refined
    /// neighbour can take a vector away.
    fn code_ranked(
        &mut self,
        (node, leaf, start): (PartitionNode, &LeafBlock, &SyntaxSnapshot),
        choices: &[LeafChoice],
        (keep, margin): (usize, Option<u128>),
        best: &mut BestLeaf,
    ) -> Result<()> {
        let mut ranked = Vec::with_capacity(choices.len());
        for &choice in choices {
            let cost = if choices.len() > keep || (margin.is_some() && choices.len() > 1) {
                codable(self.trial_cost(leaf, choice, ALL, start))?
            } else {
                Some(0)
            };
            ranked.extend(cost.map(|cost| (cost, choice)));
        }
        if let Some(margin) = margin
            && let Some(&(cost, _)) = ranked.iter().find(|(_, choice)| *choice == best.choice)
        {
            ranked.retain(|&(other, _)| other <= cost * margin / 100);
        }
        crate::sort_small_by_key(&mut ranked, |&(cost, _)| cost);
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
