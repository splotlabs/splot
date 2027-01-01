// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra luma, palette, FSC, transform-partition, and chroma mode selection for
//! [`super::TrialCoder`].

use super::*;

impl TrialCoder<'_, '_> {
    /// The luma shortlist: every mode without an angle delta, then the angle
    /// deltas of the shortlisted directional modes; then the
    /// `preset.mrl_trials` MRL lines of the `preset.mrl_modes` best directional
    /// modes with the lowest SATD (plus mode rate when `mrl_modes > 2`),
    /// appended so they displace no line-0 mode.
    /// With a `gate` only the [`GATE_MODES`] are ranked, and the list is empty
    /// when the lowest SATD exceeds the gate.
    pub(super) fn luma_shortlist(
        &mut self,
        leaf: &LeafBlock,
        gate: Option<u64>,
        cross_gate: Option<u64>,
    ) -> Result<Vec<LeafChoice>> {
        let staged = md_cache::staged_md_active(self.preset, self.coder.context);
        let screen = md_cache::screen_tools_enabled(self.preset);
        let mut ranked = Vec::with_capacity(INTRA_MODES.len());
        if gate.is_some() || cross_gate.is_some() {
            let base = estimate_search::GATE_MODES
                .iter()
                .map(|&y_mode| IntraModes {
                    y_mode,
                    ..IntraModes::DC
                });
            self.rank(leaf, base, LUMA, &mut ranked)?;
            sort_by_satd(&mut ranked);
            let limit = gate.or(cross_gate);
            if let (Some(limit), Some(&(satd, _))) = (limit, ranked.first())
                && satd > limit
            {
                return Ok(Vec::new());
            }
            if gate.is_none() {
                let extra = INTRA_MODES
                    .iter()
                    .filter(|m| !estimate_search::GATE_MODES.contains(m))
                    .map(|&y_mode| IntraModes {
                        y_mode,
                        ..IntraModes::DC
                    });
                self.rank(leaf, extra, LUMA, &mut ranked)?;
                sort_by_satd(&mut ranked);
            }
        } else {
            let base = INTRA_MODES.iter().map(|&y_mode| IntraModes {
                y_mode,
                ..IntraModes::DC
            });
            self.rank(leaf, base, LUMA, &mut ranked)?;
            sort_by_satd(&mut ranked);
        }
        if staged
            && self.motion.is_some()
            && let Some(limit) = gate
            && ranked
                .first()
                .is_some_and(|&(satd, _)| satd * 4 > limit * 3)
        {
            return Ok(vec![LeafChoice::largest(ranked[0].1)]);
        }
        if staged && ranked.first().is_some_and(|&(satd, _)| satd == 0) {
            return Ok(vec![LeafChoice::largest(ranked[0].1)]);
        }
        if self.preset.intra_rate_rank {
            self.add_mode_rate(leaf, &mut ranked, false)?;
            sort_by_satd(&mut ranked);
        }
        let budget = usize::from(self.preset.intra_modes.at(self.coder.context).max(1));
        let max_delta_dirs = if staged { 2 } else { budget };
        let mut directional = [IntraModes::DC; INTRA_MODES.len()];
        let mut dir_len = 0;
        for &(_, modes) in ranked.iter().take(budget) {
            if modes.y_mode.is_directional() {
                directional[dir_len] = modes;
                dir_len += 1;
                if dir_len == max_delta_dirs {
                    break;
                }
            }
        }
        let delta_range = if staged && self.motion.is_some() && budget <= 2 {
            if budget == 1 { 1 } else { 2 }
        } else {
            MAX_ANGLE_DELTA
        };
        let deltas = directional[..dir_len].iter().copied().flat_map(|modes| {
            (-delta_range..=delta_range)
                .filter(|&delta| delta != 0)
                .map(move |angle_delta| IntraModes {
                    angle_delta,
                    ..modes
                })
        });
        let base_len = ranked.len();
        self.rank(leaf, deltas, LUMA, &mut ranked)?;
        if self.preset.intra_rate_rank {
            self.add_mode_rate(leaf, &mut ranked[base_len..], false)?;
        }
        let angular = self.preset.dip.then(|| {
            ranked
                .iter()
                .filter(|(_, modes)| modes.y_mode.is_directional())
                .map(|&(satd, _)| satd)
                .min()
        });
        let mut shortlist = self.shortlist(ranked);
        if staged
            && !self.preset.tx_partition_search.at(self.coder.context)
            && (self.motion.is_some() || screen)
        {
            shortlist.truncate(4);
        }
        if let Some(Some(angular)) = angular {
            shortlist.extend(self.dip_candidate(leaf, angular)?);
        }
        if self.preset.mrl_trials > 0 {
            let (w, h) = leaf.dimensions()?;
            let blend = (w, h) != (4, 4); // § 7.13.2.7 `not4x4`
            let dir_limit = usize::from(self.preset.mrl_modes).clamp(1, 56);
            let mut dir = [IntraModes::DC; 56];
            let mut dir_len = 0;
            for choice in &shortlist {
                let modes = choice.intra_modes();
                if modes.y_mode.is_directional() {
                    dir[dir_len] = modes;
                    dir_len += 1;
                    if dir_len == dir_limit {
                        break;
                    }
                }
            }
            let lines = dir[..dir_len].iter().copied().flat_map(|modes| {
                MRL_LINES
                    .into_iter()
                    .filter(move |mrl| blend || !mrl.secondary)
                    .map(move |mrl| IntraModes { mrl, ..modes })
            });
            let mut ranked = Vec::with_capacity(dir_len * MRL_LINES.len());
            self.rank(leaf, lines, LUMA, &mut ranked)?;
            if dir_limit > MRL_MODES {
                self.add_mode_rate(leaf, &mut ranked, false)?;
            }
            sort_by_satd(&mut ranked);
            ranked.truncate(usize::from(self.preset.mrl_trials));
            shortlist.extend(
                ranked
                    .into_iter()
                    .map(|(_, modes)| LeafChoice::largest(modes)),
            );
        }
        Ok(shortlist)
    }

    /// The DIP predictions of `leaf` with the lowest SATD: one, when it beats
    /// the best angular SATD `angular`, or the preset's `dip_trials` best
    /// when it asks for more than one.
    fn dip_candidate(&mut self, leaf: &LeafBlock, angular: u64) -> Result<Vec<LeafChoice>> {
        if !self.syntax.dip_allowed(leaf, IntraModes::DC) {
            return Ok(Vec::new());
        }
        let modes = self.syntax.dip_modes()?;
        let candidates = (0..modes).flat_map(|mode| {
            [false, true].map(|transpose| IntraModes {
                dip: Some(Dip { mode, transpose }),
                ..IntraModes::DC
            })
        });
        let mut ranked = Vec::with_capacity(usize::from(modes) * 2);
        self.rank(leaf, candidates, LUMA, &mut ranked)?;
        if self.preset.intra_rate_rank {
            self.add_mode_rate(leaf, &mut ranked, false)?;
        }
        sort_by_satd(&mut ranked);
        let trials = usize::from(self.preset.dip_trials.max(1));
        #[cfg(test)]
        if trials > 1 {
            let key = (leaf.row4(), leaf.col4(), leaf.block_size());
            let new = ranked
                .iter()
                .take(trials)
                .enumerate()
                .filter(|&(rank, &(satd, _))| rank > 0 || satd >= angular)
                .filter_map(|(_, &(_, modes))| modes.dip.map(|dip| (key, dip)));
            crate::tile_writer::DIP_NEW.with_borrow_mut(|set| set.extend(new));
        }
        if trials == 1 {
            ranked.retain(|&(satd, _)| satd < angular);
        }
        Ok(ranked
            .into_iter()
            .take(trials)
            .map(|(_, modes)| LeafChoice::largest(modes))
            .collect())
    }

    /// Every chroma mode, CFL with derived alphas, CFL with the explicit
    /// alphas of the lowest SATD per plane (alpha 0, `CFL_SIGN_ZERO`, in at
    /// most one plane, § 5.20.7.32), and the MHCCP directions.
    fn chroma_candidates(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
    ) -> Result<Vec<IntraModes>> {
        let with = |uv_mode| IntraModes { uv_mode, ..modes };
        if self.preset.chroma_fast.at(self.coder.context) {
            return Ok(self.fast_chroma(leaf, modes));
        }
        let mut candidates: Vec<IntraModes> = INTRA_MODES
            .map(|mode| with(ChromaMode::Intra(mode)))
            .to_vec();
        if !self.syntax.cfl_allowed(leaf) {
            return Ok(candidates);
        }
        candidates.push(with(ChromaMode::CflDerived));
        let cfl = |alpha_u, alpha_v| with(ChromaMode::Cfl { alpha_u, alpha_v });
        let mut alpha_u = (u64::MAX, 0);
        let mut alpha_v = (u64::MAX, 0);
        for alpha in (-MAX_CFL_ALPHA..=MAX_CFL_ALPHA).filter(|&alpha| alpha != 0) {
            let [_, u, v] = self.plane_satd(leaf, cfl(alpha, alpha), 1..3)?;
            alpha_u = alpha_u.min((u, alpha));
            alpha_v = alpha_v.min((v, alpha));
        }
        if self.preset.cfl_rdo {
            candidates.push(cfl(alpha_u.1, alpha_v.1));
            if self.preset.cfl_zero_alpha {
                candidates.push(cfl(0, alpha_v.1));
                candidates.push(cfl(alpha_u.1, 0));
            }
        } else {
            if self.preset.cfl_zero_alpha {
                let [_, zero_u, _] = self.plane_satd(leaf, cfl(0, alpha_v.1), 1..2)?;
                let [_, _, zero_v] = self.plane_satd(leaf, cfl(alpha_u.1, 0), 2..3)?;
                let gain = |zero: u64, (best, _): (u64, i8)| best.saturating_sub(zero);
                let (gain_u, gain_v) = (gain(zero_u, alpha_u), gain(zero_v, alpha_v));
                if gain_u > 0 && gain_u >= gain_v {
                    alpha_u.1 = 0;
                } else if gain_v > 0 {
                    alpha_v.1 = 0;
                }
            }
            candidates.push(cfl(alpha_u.1, alpha_v.1));
        }
        if self.preset.mhccp && self.syntax.mhccp_allowed(leaf) {
            candidates.extend((0..3).map(|direction| with(ChromaMode::Mhccp { direction })));
        }
        Ok(candidates)
    }

    /// Adds exact AV2 mode syntax cost (`RateSink::frozen()`) scaled by
    /// luma or chroma `lambda` to each SATD entry in `ranked`.
    fn add_mode_rate(
        &mut self,
        leaf: &LeafBlock,
        ranked: &mut [(u64, IntraModes)],
        chroma: bool,
    ) -> Result<()> {
        let (w, h) = leaf.dimensions()?;
        let (tile, lambda) = if chroma {
            let (sx, sy) = self.coder.subsampling;
            let (cw, ch) = ((w >> usize::from(sx)).max(4), (h >> usize::from(sy)).max(4));
            let tile = crate::kernels::satd_tile(cw, ch);
            let lambda = self
                .lambda
                .for_chroma(self.preset.chroma_lambda_pct, sx, sy);
            (tile, lambda)
        } else {
            (crate::kernels::satd_tile(w, h), self.lambda)
        };
        let sad_lambda_q8 = lambda.sse_per_bit_q16().isqrt();
        self.syntax.without_cdf_journal(|syntax| {
            for (score, mode) in ranked {
                let mut sink = RateSink::frozen();
                syntax.write_intra_modes(leaf, *mode, &mut sink)?;
                let rate_cost =
                    tile.saturating_mul(sink.bits.0.saturating_mul(sad_lambda_q8) >> 16);
                *score = score.saturating_add(rate_cost);
            }
            Ok(())
        })
    }

    /// Ranks chroma `modes` by chroma SATD, adding exact § 5.20.5.6 / § 5.20.7.32
    /// chroma mode syntax rate when `preset.cfl_rdo` is enabled.
    fn rank_chroma(
        &mut self,
        leaf: &LeafBlock,
        modes: Vec<IntraModes>,
        ranked: &mut Vec<(u64, IntraModes)>,
    ) -> Result<()> {
        self.rank(leaf, modes, CHROMA, ranked)?;
        if self.preset.cfl_rdo {
            self.add_mode_rate(leaf, ranked, true)?;
        }
        Ok(())
    }

    /// Adds to `candidates` the `V_PRED` and `H_PRED` DPCM luma (`luma`) or
    /// chroma of `base` when the preset searches DPCM in a lossless frame.
    fn push_dpcm(&self, candidates: &mut Vec<LeafChoice>, base: LeafChoice, luma: bool) {
        if !self.preset.lossless_dpcm || !self.syntax.dpcm_allowed() {
            return;
        }
        candidates.extend([IntraMode::Vertical, IntraMode::Horizontal].map(|mode| {
            let (m, d) = (base.intra_modes(), base.dpcm());
            let (modes, dpcm) = if luma {
                (IntraModes { y_mode: mode, ..m }, Dpcm { y: true, ..d })
            } else {
                (
                    IntraModes {
                        uv_mode: ChromaMode::Intra(mode),
                        ..m
                    },
                    Dpcm { uv: true, ..d },
                )
            };
            base.with_modes(modes).with_dpcm(dpcm)
        }));
    }

    /// The best chroma mode of the `CHROMA_PART` leaf `leaf` over its
    /// collocated luma: the shortlist of chroma SATD, then RD trials.
    pub(super) fn chroma_choice(
        &mut self,
        leaf: &LeafBlock,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let modes = self.chroma_candidates(leaf, IntraModes::DC)?;
        let mut ranked = Vec::new();
        self.rank_chroma(leaf, modes, &mut ranked)?;
        let mut candidates = self.shortlist(ranked);
        self.push_dpcm(&mut candidates, LeafChoice::DC, false);
        self.best_chroma(leaf, candidates, start)
    }

    fn best_chroma(
        &mut self,
        leaf: &LeafBlock,
        candidates: Vec<LeafChoice>,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let prev = self.coder.cctx_mode_trial;
        self.coder.cctx_mode_trial = true;
        let res = self.best(leaf, candidates, CHROMA, start);
        self.coder.cctx_mode_trial = prev;
        res
    }

    /// The best intra choice of `leaf`: luma modes on luma alone, FSC
    /// competition, palette competition, transform partitions, and chroma mode.
    pub(super) fn intra_choice(
        &mut self,
        node: PartitionNode,
        leaf: &LeafBlock,
        start: &SyntaxSnapshot,
        gate: Option<u64>,
        cross_gate: Option<u64>,
    ) -> Result<Option<LeafChoice>> {
        let staged = md_cache::staged_md_active(self.preset, self.coder.context);
        let screen = md_cache::screen_tools_enabled(self.preset);
        let luma = self.luma_shortlist(leaf, gate, cross_gate)?;
        if luma.is_empty() {
            return Ok(None);
        }
        let pal_sizes = if self.preset.palette && self.syntax.palette_allowed(leaf) {
            let limit = if self.preset.palette_rdo { 128 } else { 64 };
            let distinct = self.coder.palette.count_for_depth_limit(
                &self.syntax.samples,
                leaf,
                self.coder.bit_depth,
                limit,
            )?;
            if self.preset.palette_rdo {
                crate::palette::PaletteSearch::trial_sizes_rdo(distinct)
            } else {
                crate::palette::PaletteSearch::trial_sizes(distinct)
            }
        } else {
            &[][..]
        };
        let prev_estimate = self.estimate;
        let use_staged_estimate = staged
            && !prev_estimate
            && self.preset.tcq_type_trellis
            && self.preset.tx_type_depth.at(self.coder.context) >= 2
            && !self.syntax.dpcm_allowed();
        if use_staged_estimate {
            self.estimate = true;
        }
        let tx_search = self.preset.tx_partition_search.at(self.coder.context);
        let (mut choice, alt_mode) = {
            let (mut choice, alt_mode) = if tx_search
                && !self.estimate
                && self.preset.full_trials.at(self.coder.context) > 0
                && luma.len() > 1
                && !screen
            {
                self.best_diverse_luma(leaf, luma, start)?
            } else {
                self.coder.ist_mode_trial = true;
                let res = self.best(leaf, luma, LUMA, start);
                self.coder.ist_mode_trial = false;
                (res?, None)
            };
            self.estimate = prev_estimate;
            if !pal_sizes.is_empty() {
                let mut candidates = vec![choice];
                let (cache, cache_len) = if self.preset.palette_rdo {
                    self.syntax.palette_cache(leaf)
                } else {
                    ([0; crate::encoder_syntax::PALETTE_COLORS * 2], 0)
                };
                for &size in pal_sizes {
                    if self.preset.palette_rdo {
                        let pals = self.coder.palette.palette_with_cache(
                            size,
                            &cache[..cache_len],
                            self.lambda,
                            self.coder.bit_depth,
                        );
                        for pal in pals {
                            let pal_choice = LeafChoice::largest(IntraModes {
                                palette: Some(pal),
                                ..IntraModes::DC
                            });
                            if !candidates.contains(&pal_choice) {
                                self.coder
                                    .palette
                                    .map_rd(leaf, &pal, self.syntax, self.lambda)?;
                                candidates.push(pal_choice);
                            }
                        }
                    } else if let Some(pal) = self.coder.palette.palette(size) {
                        let pal_choice = LeafChoice::largest(IntraModes {
                            palette: Some(pal),
                            ..IntraModes::DC
                        });
                        if !candidates.contains(&pal_choice) {
                            candidates.push(pal_choice);
                        }
                    }
                }
                choice = self.best(leaf, candidates, LUMA, start)?;
            }
            if (self.preset.fsc || self.preset.idtx_intra) && self.syntax.fsc_allowed(leaf) {
                let fsc = LeafChoice::largest(IntraModes {
                    fsc: true,
                    ..choice.intra_modes()
                });
                let mut candidates = vec![choice, fsc];
                if self.coder.lossless && self.syntax.lossless_tx_size_allowed(leaf) {
                    let forced = {
                        #[cfg(test)]
                        {
                            FORCE_LOSSLESS_FSC.get()
                        }
                        #[cfg(not(test))]
                        {
                            false
                        }
                    };
                    if forced || fsc_lossless_multi_subblock(self.coder, self.syntax, leaf, fsc)? {
                        candidates.push(LeafChoice {
                            lossless_tx_size: true,
                            ..fsc
                        });
                    }
                    #[cfg(test)]
                    if FORCE_LOSSLESS_FSC.get() {
                        candidates.retain(|c| c.lossless_tx_size);
                    }
                    self.syntax.restore(start)?;
                }
                choice = self.best(leaf, candidates, LUMA, start)?;
            }
            (choice, alt_mode)
        };
        if self.preset.lossless_dpcm && self.syntax.dpcm_allowed() {
            let mut candidates = vec![choice];
            self.push_dpcm(&mut candidates, LeafChoice::DC, true);
            choice = self.best(leaf, candidates, LUMA, start)?;
        }
        if choice.intra_modes().palette.is_none() && tx_search {
            let partitions = self.syntax.luma_tx_partitions(leaf)?;
            if partitions.len() > 1 {
                if use_staged_estimate && !screen {
                    self.estimate = true;
                }
                choice = self.search_intra_tx_partitions(
                    leaf,
                    choice,
                    alt_mode,
                    &partitions,
                    staged,
                    start,
                )?;
            }
        }
        if leaf.has_chroma() {
            self.coder.scalar = !self.preset.tcq_type_trellis || staged;
            let luma = self.trial(leaf, choice, LUMA);
            self.coder.scalar = false;
            luma?;
            let luma = self.save(node, None)?;
            let modes = self.chroma_candidates(leaf, choice.intra_modes())?;
            let mut ranked = Vec::new();
            self.rank_chroma(leaf, modes, &mut ranked)?;
            let mut chroma: Vec<LeafChoice> = self
                .shortlist(ranked)
                .into_iter()
                .map(|candidate| choice.with_modes(candidate.intra_modes()))
                .collect();
            if staged && !self.preset.chroma_fast.at(self.coder.context) {
                chroma.truncate(if screen { 2 } else { 4 });
            }
            self.push_dpcm(&mut chroma, choice, false);
            if staged
                && screen
                && !prev_estimate
                && self.preset.tcq_type_trellis
                && self.preset.tx_type_depth.at(self.coder.context) >= 2
                && !self.syntax.dpcm_allowed()
            {
                self.estimate = true;
            }
            choice = self.best_chroma(leaf, chroma, &luma)?;
            self.syntax.restore(start)?;
        }
        self.estimate = prev_estimate;
        Ok(Some(choice))
    }

    fn best_diverse_luma(
        &mut self,
        leaf: &LeafBlock,
        candidates: Vec<LeafChoice>,
        start: &SyntaxSnapshot,
    ) -> Result<(LeafChoice, Option<LeafChoice>)> {
        self.coder.ist_mode_trial = true;
        let res = (|| {
            let candidates = self.mds1(leaf, candidates, LUMA, start)?;
            if let [only] = candidates.as_slice() {
                self.syntax.restore(start)?;
                return Ok((*only, None));
            }
            let candidate = self.preset.full_trials.at(self.coder.context) == 0;
            let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
            let costs = self.trial_costs(leaf, &candidates, &LUMA, start, candidate)?;
            let mut best: Option<(u128, LeafChoice)> = None;
            let mut winner = 0usize;
            for (index, (&choice, &cost)) in candidates.iter().zip(&costs).enumerate() {
                if best.is_none_or(|(best_j, _)| cost < best_j) {
                    best = Some((cost, choice));
                    winner = index;
                }
            }
            let (_, best_choice) = best.ok_or(TileWriterError::Shape("no leaf candidate"))?;
            let best_smooth = is_smooth_intra(best_choice.intra_modes().y_mode);
            let mut alt: Option<(u128, LeafChoice)> = None;
            for (&choice, &cost) in candidates.iter().zip(&costs) {
                if is_smooth_intra(choice.intra_modes().y_mode) != best_smooth
                    && alt.is_none_or(|(alt_j, _)| cost < alt_j)
                {
                    alt = Some((cost, choice));
                }
            }
            if let Some(trace) = &mut self.coder.trace {
                let outcomes = (ModeOutcome::Selected, ModeOutcome::Rejected);
                trace.settle(traced, [winner], outcomes);
            }
            self.syntax.restore(start)?;
            Ok((best_choice, alt.map(|(_, choice)| choice)))
        })();
        self.coder.ist_mode_trial = false;
        res
    }

    fn search_intra_tx_partitions(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        alt_mode: Option<LeafChoice>,
        partitions: &[TxPartition],
        staged: bool,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let base = LeafChoice {
            tx_partition: partitions[0],
            ..choice
        };
        let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
        let mut best_rd = self.trial_cost(leaf, base, LUMA, start)?;
        if staged && !self.coded {
            if let Some(trace) = &mut self.coder.trace {
                trace.settle(traced, [0], (ModeOutcome::Selected, ModeOutcome::Rejected));
            }
            self.syntax.restore(start)?;
            return Ok(base);
        }
        let mut best_choice = base;
        let mut best_trial = 0usize;
        let mut trial_idx = 1usize;
        let (w, h) = leaf.dimensions()?;
        let part_costs =
            crate::tx_partition::luma_tx_partition_costs(self.syntax, leaf, partitions)?;
        let alt = alt_mode.filter(|a| {
            let (am, cm) = (a.intra_modes(), choice.intra_modes());
            am != cm
                && is_smooth_intra(cm.y_mode)
                && !is_smooth_intra(am.y_mode)
                && !cm.fsc
                && choice.dpcm() == crate::encoder_syntax::Dpcm::OFF
        });
        let max_keep = if staged { 3 } else { partitions.len() };
        for mode_cand in [Some(choice), alt].into_iter().flatten() {
            self.syntax.restore(start)?;
            let mut residual = core::mem::take(&mut self.coder.scratch[0]);
            let extracted = crate::tx_partition::choice_luma_residual(
                self.syntax,
                leaf,
                mode_cand,
                &mut residual,
            )?;
            let ranked = if extracted {
                crate::tx_partition::rank_tx_partitions(
                    (&residual, w, (w, h)),
                    partitions,
                    &part_costs,
                    self.lambda.sse_per_bit_q16(),
                    max_keep,
                )
            } else {
                splot_core::tile::InlineVec::empty(TxPartition::None)
            };
            self.coder.scratch[0] = residual;
            let iter_parts: &[TxPartition] = if ranked.is_empty() {
                partitions
            } else {
                &ranked
            };
            for &tx_partition in iter_parts {
                if mode_cand == choice && tx_partition == partitions[0] {
                    continue;
                }
                let p_idx = partitions
                    .iter()
                    .position(|&p| p == tx_partition)
                    .unwrap_or(0);
                let p_cost = part_costs.get(p_idx).copied().unwrap_or(0);
                let total_luma = crate::tx_partition::partition_subblock_count(tx_partition);
                let cand = LeafChoice {
                    tx_partition,
                    ..mode_cand
                };
                let trial = trial_idx;
                trial_idx += 1;
                if let Some(cost) = self.coded_trial_with_cutoff(
                    leaf,
                    cand,
                    LUMA,
                    start,
                    (best_rd, p_cost, total_luma),
                )? && cost < best_rd
                {
                    best_rd = cost;
                    best_choice = cand;
                    best_trial = trial;
                }
            }
        }
        if !choice.intra_modes().fsc
            && best_choice.tx_partition != partitions[0]
            && !self.coder.lossless
            && (self.preset.fsc || self.preset.idtx_intra)
            && self.syntax.fsc_allowed(leaf)
        {
            let split_fsc = best_choice.with_modes(IntraModes {
                fsc: true,
                ..best_choice.intra_modes()
            });
            self.syntax.restore(start)?;
            let base_proxy = self.coder.fsc_proxy_cost(self.syntax, leaf, best_choice)?;
            self.syntax.restore(start)?;
            let fsc_proxy = self.coder.fsc_proxy_cost(self.syntax, leaf, split_fsc)?;
            if let (Some(base_proxy), Some(fsc_proxy)) = (base_proxy, fsc_proxy)
                && fsc_proxy < base_proxy
            {
                let p_idx = partitions
                    .iter()
                    .position(|&p| p == best_choice.tx_partition)
                    .unwrap_or(0);
                let p_cost = part_costs.get(p_idx).copied().unwrap_or(0);
                let total_luma =
                    crate::tx_partition::partition_subblock_count(best_choice.tx_partition);
                let trial = trial_idx;
                if let Some(cost) = self.coded_trial_with_cutoff(
                    leaf,
                    split_fsc,
                    LUMA,
                    start,
                    (best_rd, p_cost, total_luma),
                )? && cost < best_rd
                {
                    best_choice = split_fsc;
                    best_trial = trial;
                }
            }
        }
        if let Some(trace) = &mut self.coder.trace {
            let outcomes = (ModeOutcome::Selected, ModeOutcome::Rejected);
            trace.settle(traced, [best_trial], outcomes);
        }
        self.syntax.restore(start)?;
        Ok(best_choice)
    }
}

fn fsc_lossless_multi_subblock(
    coder: &mut SourceResidualCoder<'_>,
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    fsc: LeafChoice,
) -> Result<bool> {
    let modes = fsc.intra_modes();
    if let Some(palette) = modes.palette.as_ref() {
        syntax.set_palette_map(coder.palette.map(&syntax.samples, leaf, palette)?);
    }
    syntax.set_leaf_lossless_tx_size(true);
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let Some(&tx) = blocks.first().filter(|t| t.plane == 0) else {
        return Ok(false);
    };
    syntax.predict(0)?;
    coder.start_block(syntax, &tx)?;
    let (log2_w, log2_h) = crate::encoder_syntax::tx_log2(tx.tx_size)?;
    let (w, h) = (1usize << log2_w, 1usize << log2_h);
    let Some(bx) = &coder.block else {
        return Ok(false);
    };
    let block = &bx.0;
    if block.empty {
        return Ok(true);
    }
    if block.residual.len() < w * h {
        return Ok(false);
    }
    let (w4, h4) = (w / 4, h / 4);
    let mut nz_sub = 0u32;
    for sy in 0..h4 {
        for sx in 0..w4 {
            let sub_nz = (0..4).any(|dy| {
                block.residual[(sy * 4 + dy) * w + sx * 4..][..4]
                    .iter()
                    .any(|&v| v != 0)
            });
            if sub_nz {
                nz_sub += 1;
                if nz_sub >= 2 {
                    return Ok(true);
                }
            }
        }
    }
    Ok(nz_sub != 1)
}

const fn is_smooth_intra(mode: IntraMode) -> bool {
    !mode.is_directional() && !mode.is_paeth()
}
