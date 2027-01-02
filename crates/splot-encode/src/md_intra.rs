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
        let fast = self.syntax.fast_intra_block(leaf)?;
        let mut ranked = Vec::with_capacity(INTRA_MODES.len());
        if gate.is_some() || cross_gate.is_some() {
            let mut gate_modes = [IntraMode::Dc; 7];
            let mut gate_len = estimate_search::GATE_MODES.len();
            for (dst, &src) in gate_modes.iter_mut().zip(&estimate_search::GATE_MODES) {
                *dst = src;
            }
            if let Some(block) = fast.as_ref()
                && let Some(dirs) = self.syntax.samples.rank_directions(block)?
            {
                let diag = dirs.plain[0];
                if !gate_modes[..gate_len].contains(&diag) {
                    gate_modes[gate_len] = diag;
                    gate_len += 1;
                }
            }
            self.rank_luma_modes(leaf, fast.as_ref(), &gate_modes[..gate_len], &mut ranked)?;
            sort_by_satd(&mut ranked);
            let limit = gate.or(cross_gate);
            if let (Some(limit), Some(&(satd, _))) = (limit, ranked.first())
                && satd > limit
            {
                return Ok(Vec::new());
            }
            if gate.is_none() {
                let mut extra = [IntraMode::Dc; INTRA_MODES.len()];
                let mut extra_len = 0usize;
                for &m in &INTRA_MODES {
                    if !gate_modes[..gate_len].contains(&m) {
                        extra[extra_len] = m;
                        extra_len += 1;
                    }
                }
                self.rank_luma_modes(leaf, fast.as_ref(), &extra[..extra_len], &mut ranked)?;
                sort_by_satd(&mut ranked);
            }
        } else {
            self.rank_luma_modes(leaf, fast.as_ref(), &INTRA_MODES, &mut ranked)?;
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
        let best_line0 = ranked.first().map_or(u64::MAX, |&(score, _)| score);
        let mut dir_scores = [(IntraModes::DC, u64::MAX); 56];
        let mut dir_score_len = 0usize;
        if self.preset.mrl_trials > 0 {
            sort_by_satd(&mut ranked);
            for &(score, modes) in &ranked {
                if modes.y_mode.is_directional() && dir_score_len < dir_scores.len() {
                    dir_scores[dir_score_len] = (modes, score);
                    dir_score_len += 1;
                }
            }
        }
        let mut shortlist = self.shortlist(ranked);
        if staged
            && !self.preset.tx_partition_search.at(self.coder.context)
            && (self.motion.is_some() || screen)
        {
            shortlist.truncate(4);
        }
        if let Some(Some(angular)) = angular {
            shortlist.extend(self.dip_candidate(leaf, fast.as_ref(), angular)?);
        }
        if self.preset.mrl_trials > 0 {
            let (w, h) = leaf.dimensions()?;
            let blend = (w, h) != (4, 4); // § 7.13.2.7 `not4x4`
            let dir_limit = usize::from(self.preset.mrl_modes).clamp(1, 56);
            let mut dir = [(IntraModes::DC, u64::MAX); 56];
            let mut dir_len = 0;
            for choice in &shortlist {
                let modes = choice.intra_modes();
                if modes.y_mode.is_directional() {
                    let score = dir_scores[..dir_score_len]
                        .iter()
                        .find(|&&(m, _)| m == modes)
                        .map_or(u64::MAX, |&(_, s)| s);
                    dir[dir_len] = (modes, score);
                    dir_len += 1;
                    if dir_len == dir_limit {
                        break;
                    }
                }
            }
            let lines = dir[..dir_len].iter().copied().flat_map(|(modes, score)| {
                let sec_ok = blend && score <= best_line0.saturating_mul(2);
                MRL_LINES
                    .into_iter()
                    .filter(move |mrl| sec_ok || !mrl.secondary)
                    .map(move |mrl| IntraModes { mrl, ..modes })
            });
            let mut ranked = Vec::with_capacity(dir_len * MRL_LINES.len());
            self.rank(leaf, lines, LUMA, &mut ranked)?;
            if self.preset.intra_rate_rank || dir_limit > 2 {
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

    /// Ranks `modes` over luma, using single-pass border-only prediction for
    /// non-diagonal modes when `fast` is available.
    fn rank_luma_modes(
        &mut self,
        leaf: &LeafBlock,
        fast: Option<&crate::encoder_syntax::FastIntraBlock>,
        modes: &[IntraMode],
        ranked: &mut Vec<(u64, IntraModes)>,
    ) -> Result<()> {
        let Some(block) = fast else {
            let iter = modes.iter().map(|&y_mode| IntraModes {
                y_mode,
                ..IntraModes::DC
            });
            return self.rank(leaf, iter, LUMA, ranked);
        };
        let is_plain = |m: IntraMode| {
            !m.is_directional() || matches!(m, IntraMode::Vertical | IntraMode::Horizontal)
        };
        let mut plain = [IntraMode::Dc; 7];
        let mut plen = 0usize;
        for &m in modes {
            if is_plain(m) && plen < plain.len() {
                plain[plen] = m;
                plen += 1;
            }
        }
        if plen > 0 {
            let costs = self
                .syntax
                .samples
                .fast_intra_costs(block, &plain[..plen], false)?;
            for &m in &plain[..plen] {
                ranked.push((
                    costs[m as usize],
                    IntraModes {
                        y_mode: m,
                        ..IntraModes::DC
                    },
                ));
            }
        }
        let diag = modes
            .iter()
            .filter(|&&m| !is_plain(m))
            .map(|&y_mode| IntraModes {
                y_mode,
                ..IntraModes::DC
            });
        self.rank(leaf, diag, LUMA, ranked)
    }

    /// The DIP predictions of `leaf` with the lowest SATD: one, when it beats
    /// the best angular SATD `angular`, or the preset's `dip_trials` best
    /// when it asks for more than one.
    fn dip_candidate(
        &mut self,
        leaf: &LeafBlock,
        fast: Option<&crate::encoder_syntax::FastIntraBlock>,
        angular: u64,
    ) -> Result<Vec<LeafChoice>> {
        if !self.syntax.dip_allowed(leaf, IntraModes::DC) {
            return Ok(Vec::new());
        }
        let trials = usize::from(self.preset.dip_trials.max(1));
        let rate_aware = self.preset.intra_rate_rank || trials > 1;
        let mut ranked = if let Some(block) = fast {
            let raw = self.syntax.samples.fast_dip_scores(block)?;
            let mut fast_ranked = [(0u64, 0u64, IntraModes::DC); 12];
            if rate_aware {
                let (w, h) = leaf.dimensions()?;
                let rates = self.syntax.luma_mode_rates(leaf)?;
                let sad_lambda_q8 = self.lambda.sse_per_bit_q16().isqrt();
                let tile = crate::kernels::satd_tile(w, h);
                for (slot, (mode, transpose, satd)) in fast_ranked.iter_mut().zip(raw) {
                    let modes = IntraModes {
                        dip: Some(Dip { mode, transpose }),
                        ..IntraModes::DC
                    };
                    let bits = rates.of(modes)?;
                    let rate_cost = tile.saturating_mul(bits.0.saturating_mul(sad_lambda_q8) >> 16);
                    *slot = (satd.saturating_add(rate_cost), satd, modes);
                }
            } else {
                for (slot, (mode, transpose, satd)) in fast_ranked.iter_mut().zip(raw) {
                    *slot = (
                        satd,
                        satd,
                        IntraModes {
                            dip: Some(Dip { mode, transpose }),
                            ..IntraModes::DC
                        },
                    );
                }
            }
            crate::sort_small_by_key(&mut fast_ranked, |&(score, ..)| score);
            let mut out: Vec<(u64, IntraModes)> = fast_ranked[..trials.min(fast_ranked.len())]
                .iter()
                .map(|&(score, satd, modes)| {
                    (
                        if self.preset.intra_rate_rank {
                            score
                        } else {
                            satd
                        },
                        modes,
                    )
                })
                .collect();
            if !self.preset.intra_rate_rank && rate_aware {
                sort_by_satd(&mut out);
            }
            out
        } else {
            let modes = self.syntax.dip_modes()?;
            let candidates = (0..modes).flat_map(|mode| {
                [false, true].map(|transpose| IntraModes {
                    dip: Some(Dip { mode, transpose }),
                    ..IntraModes::DC
                })
            });
            let mut out = Vec::with_capacity(usize::from(modes) * 2);
            self.rank(leaf, candidates, LUMA, &mut out)?;
            if self.preset.intra_rate_rank {
                self.add_mode_rate(leaf, &mut out, false)?;
            }
            sort_by_satd(&mut out);
            out
        };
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
            let limit = if self.preset.intra_rate_rank {
                angular.saturating_mul(9) / 8
            } else {
                angular
            };
            ranked.retain(|&(score, _)| {
                if self.preset.intra_rate_rank {
                    score <= limit
                } else {
                    score < limit
                }
            });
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
        if (self.preset.cfl_rdo || self.preset.cfl_zero_alpha)
            && let Some((su, sv)) = self.syntax.cfl_alpha_satds(leaf)?
        {
            let (alpha_u, alpha_v, [zero_u, zero_v]) =
                crate::kernels::cfl::best_alpha_pair(&su, &sv);
            if self.preset.cfl_rdo {
                if alpha_u.1 != 0 && alpha_v.1 != 0 {
                    candidates.push(cfl(alpha_u.1, alpha_v.1));
                }
                if self.preset.cfl_zero_alpha {
                    if alpha_v.1 != 0 {
                        candidates.push(cfl(0, alpha_v.1));
                    }
                    if alpha_u.1 != 0 {
                        candidates.push(cfl(alpha_u.1, 0));
                    }
                }
            } else if self.preset.cfl_zero_alpha {
                let (w, h) = leaf.dimensions()?;
                let (sx, sy) = self.coder.subsampling;
                let (cw, ch) = ((w >> usize::from(sx)).max(4), (h >> usize::from(sy)).max(4));
                let tile = crate::kernels::satd_tile(cw, ch);
                let lambda = self
                    .lambda
                    .for_chroma(self.preset.chroma_lambda_pct, sx, sy);
                let sad_lambda_q8 = lambda.sse_per_bit_q16().isqrt();
                let mut best = (u64::MAX, alpha_u.1, alpha_v.1);
                for (satd, au, av) in [
                    (alpha_u.0.saturating_add(alpha_v.0), alpha_u.1, alpha_v.1),
                    (zero_u.saturating_add(alpha_v.0), 0, alpha_v.1),
                    (alpha_u.0.saturating_add(zero_v), alpha_u.1, 0),
                ] {
                    if au == 0 && av == 0 {
                        continue;
                    }
                    let bits = self.syntax.chroma_mode_rate(leaf, cfl(au, av))?;
                    let rate = tile.saturating_mul(bits.0.saturating_mul(sad_lambda_q8) >> 16);
                    let score = satd.saturating_add(rate);
                    if score < best.0 {
                        best = (score, au, av);
                    }
                }
                if best.1 != 0 || best.2 != 0 {
                    candidates.push(cfl(best.1, best.2));
                }
            }
        } else {
            let mut alpha_u = (u64::MAX, 0);
            let mut alpha_v = (u64::MAX, 0);
            for alpha in (-8..=8i8).filter(|&alpha| alpha != 0) {
                let [_, u, v] = self.plane_satd(leaf, cfl(alpha, alpha), 1..3)?;
                alpha_u = alpha_u.min((u, alpha));
                alpha_v = alpha_v.min((v, alpha));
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
        if !chroma {
            let rates = self.syntax.luma_mode_rates(leaf)?;
            let sad_lambda_q8 = self.lambda.sse_per_bit_q16().isqrt();
            let tile = crate::kernels::satd_tile(w, h);
            for (score, mode) in ranked {
                let bits = rates.of(*mode)?;
                let rate_cost = tile.saturating_mul(bits.0.saturating_mul(sad_lambda_q8) >> 16);
                *score = score.saturating_add(rate_cost);
            }
            return Ok(());
        }
        let (sx, sy) = self.coder.subsampling;
        let (cw, ch) = ((w >> usize::from(sx)).max(4), (h >> usize::from(sy)).max(4));
        let tile = crate::kernels::satd_tile(cw, ch);
        let lambda = self
            .lambda
            .for_chroma(self.preset.chroma_lambda_pct, sx, sy);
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
        if self.preset.cfl_rdo || self.preset.mhccp {
            self.add_mode_rate(leaf, ranked, true)?;
        }
        Ok(())
    }

    /// Adds surviving `V_PRED` and `H_PRED` DPCM luma (`luma`) or chroma of
    /// `base` when the preset searches DPCM in a lossless frame.
    fn push_dpcm(
        &mut self,
        leaf: &LeafBlock,
        candidates: &mut Vec<LeafChoice>,
        base: LeafChoice,
        luma: bool,
    ) -> Result<()> {
        if !self.preset.lossless_dpcm || !self.syntax.dpcm_allowed() {
            return Ok(());
        }
        crate::fast_md::push_dpcm_candidates(self.syntax, leaf, base, luma, candidates)
    }

    /// The best chroma mode of the `CHROMA_PART` leaf `leaf` over its
    /// collocated luma: the shortlist of chroma SATD, then RD trials.
    pub(super) fn chroma_choice(
        &mut self,
        leaf: &LeafBlock,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let base = match leaf.chroma_part_luma() {
            Some((y_mode, angle_delta)) => IntraModes {
                y_mode,
                angle_delta,
                ..IntraModes::DC
            },
            None => IntraModes::DC,
        };
        let modes = self.chroma_candidates(leaf, base)?;
        let mut ranked = Vec::new();
        self.rank_chroma(leaf, modes, &mut ranked)?;
        let mut candidates = self.shortlist(ranked);
        let base_choice = LeafChoice::largest(base);
        self.push_dpcm(leaf, &mut candidates, base_choice, false)?;
        self.best_chroma(leaf, &candidates, start).map(|(_, c)| c)
    }

    fn best_chroma(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        start: &SyntaxSnapshot,
    ) -> Result<(Option<u128>, LeafChoice)> {
        let prev = self.coder.cctx_mode_trial;
        self.coder.cctx_mode_trial = true;
        let res = self.best_scored(leaf, candidates, CHROMA, start);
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
        let non_dip_best = luma.iter().find(|c| c.intra_modes().dip.is_none()).copied();
        let prev_estimate = self.estimate;
        let tx_search = self.preset.tx_partition_search.at(self.coder.context);
        let full_trials = self.preset.full_trials.at(self.coder.context);
        let joint_chroma = full_trials > 0
            && leaf.has_chroma()
            && !leaf.is_chroma_part()
            && (self.preset.mhccp || self.preset.cfl_rdo);
        let staged_diverse = staged
            && !prev_estimate
            && tx_search
            && !screen
            && !self.syntax.dpcm_allowed()
            && luma.len() > 1
            && full_trials == 0;
        let use_staged_estimate = staged
            && !prev_estimate
            && self.preset.tcq_type_trellis
            && self.preset.tx_type_depth.at(self.coder.context) >= 2
            && !self.syntax.dpcm_allowed();
        if use_staged_estimate && !staged_diverse {
            self.estimate = true;
        }
        let (mut choice, alt_mode, runner_up) = {
            let (mut choice, alt_mode, mut runner_up) = if staged_diverse {
                self.best_diverse_luma(leaf, &luma, start, Some(2))?
            } else if tx_search && !self.estimate && full_trials > 0 && luma.len() > 1 && !screen {
                self.best_diverse_luma(leaf, &luma, start, None)?
            } else if joint_chroma && luma.len() > 1 {
                self.coder.ist_mode_trial = true;
                let res = self.best_top2_luma(leaf, &luma, start);
                self.coder.ist_mode_trial = false;
                let (best_c, second_c) = res?;
                (best_c, None, second_c)
            } else {
                self.coder.ist_mode_trial = true;
                let res = self.best(leaf, &luma, LUMA, start);
                self.coder.ist_mode_trial = false;
                (res?, None, None)
            };
            self.estimate = prev_estimate;
            if !pal_sizes.is_empty() {
                choice = self.choose_palette(leaf, pal_sizes, choice, start)?;
                if choice.intra_modes().palette.is_some() {
                    runner_up = None;
                }
            }
            if (self.preset.fsc || self.preset.idtx_intra) && self.syntax.fsc_allowed(leaf) {
                let fsc_of = |c: LeafChoice| {
                    LeafChoice::largest(IntraModes {
                        fsc: true,
                        ..c.intra_modes()
                    })
                };
                let fsc = fsc_of(choice);
                let mut candidates = vec![choice, fsc];
                if choice.intra_modes().dip.is_some()
                    && let Some(non_dip) = non_dip_best
                {
                    for cand in [non_dip, fsc_of(non_dip)] {
                        if !candidates.contains(&cand) {
                            candidates.push(cand);
                        }
                    }
                }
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
                choice = self.best(leaf, &candidates, LUMA, start)?;
                if choice.intra_modes().palette.is_some() {
                    runner_up = None;
                }
            }
            (choice, alt_mode, runner_up)
        };
        if self.preset.lossless_dpcm && self.syntax.dpcm_allowed() {
            let mut candidates = vec![choice];
            self.push_dpcm(leaf, &mut candidates, LeafChoice::DC, true)?;
            if candidates.len() > 1 {
                choice = self.best(leaf, &candidates, LUMA, start)?;
            }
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
            let second = runner_up.filter(|&alt| joint_chroma && alt != choice);
            let mut best_joint = self.finish_luma_chroma(
                node,
                leaf,
                choice,
                (staged, screen, prev_estimate),
                second.is_some(),
                start,
            )?;
            if let Some(alt) = second {
                let alt_joint = self.finish_luma_chroma(
                    node,
                    leaf,
                    alt,
                    (staged, screen, prev_estimate),
                    true,
                    start,
                )?;
                if alt_joint.1 < best_joint.1 {
                    best_joint = alt_joint;
                }
            }
            choice = best_joint.0;
            self.syntax.restore(start)?;
        }
        self.estimate = prev_estimate;
        Ok(Some(choice))
    }

    fn finish_luma_chroma(
        &mut self,
        node: PartitionNode,
        leaf: &LeafBlock,
        luma_choice: LeafChoice,
        (staged, screen, prev_estimate): (bool, bool, bool),
        need_cost: bool,
        start: &SyntaxSnapshot,
    ) -> Result<(LeafChoice, u128)> {
        self.syntax.restore(start)?;
        self.coder.scalar = !self.preset.tcq_type_trellis || staged;
        let luma_rd = self.trial(leaf, luma_choice, LUMA);
        self.coder.scalar = false;
        luma_rd?;
        let luma = self.save(node, None)?;
        let modes = self.chroma_candidates(leaf, luma_choice.intra_modes())?;
        let mut ranked = Vec::new();
        self.rank_chroma(leaf, modes, &mut ranked)?;
        let mut chroma: Vec<LeafChoice> = self
            .shortlist(ranked)
            .into_iter()
            .map(|candidate| luma_choice.with_modes(candidate.intra_modes()))
            .collect();
        if staged && !self.preset.chroma_fast.at(self.coder.context) {
            chroma.truncate(if screen { 2 } else { 4 });
        }
        self.push_dpcm(leaf, &mut chroma, luma_choice, false)?;
        if staged
            && screen
            && !prev_estimate
            && self.preset.tcq_type_trellis
            && self.preset.tx_type_depth.at(self.coder.context) >= 2
            && !self.syntax.dpcm_allowed()
        {
            self.estimate = true;
        }
        let (_, chosen) = self.best_chroma(leaf, &chroma, &luma)?;
        self.estimate = prev_estimate;
        let total = if need_cost {
            self.trial_cost(leaf, chosen, ALL, start)?
        } else {
            0
        };
        Ok((chosen, total))
    }

    fn best_top2_luma(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        start: &SyntaxSnapshot,
    ) -> Result<(LeafChoice, Option<LeafChoice>)> {
        let candidates = self.mds1(leaf, candidates, LUMA, start)?;
        if let [only] = &*candidates {
            self.syntax.restore(start)?;
            return Ok((*only, None));
        }
        let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
        let costs = self.trial_costs(leaf, &candidates, &LUMA, start, false)?;
        let (best, second, winner) = top2_choices(&candidates, &costs)?;
        if let Some(trace) = &mut self.coder.trace {
            let outcomes = (ModeOutcome::Selected, ModeOutcome::Rejected);
            trace.settle(traced, [winner], outcomes);
        }
        self.syntax.restore(start)?;
        Ok((best, second))
    }

    fn best_diverse_luma(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        start: &SyntaxSnapshot,
        staged_keep: Option<usize>,
    ) -> Result<(LeafChoice, Option<LeafChoice>, Option<LeafChoice>)> {
        self.coder.ist_mode_trial = true;
        let res = (|| {
            let (candidates, pre_costs) = if let Some(keep) = staged_keep {
                let kept: Cow<'_, [LeafChoice]> = if candidates.len() > keep {
                    let est_traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
                    self.estimate = true;
                    let est = self.trial_costs(leaf, candidates, &LUMA, start, true)?;
                    self.estimate = false;
                    let mut ranked: Vec<(u128, usize)> = est.iter().copied().zip(0..).collect();
                    crate::sort_small(&mut ranked);
                    ranked.truncate(keep);
                    crate::sort_small_by_key(&mut ranked, |&(_, index)| index);
                    if let Some(trace) = &mut self.coder.trace {
                        trace.settle(
                            est_traced,
                            ranked.iter().map(|&(_, index)| index),
                            (ModeOutcome::Advanced, ModeOutcome::Pruned),
                        );
                    }
                    Cow::Owned(
                        ranked
                            .into_iter()
                            .map(|(_, index)| candidates[index])
                            .collect(),
                    )
                } else {
                    Cow::Borrowed(candidates)
                };
                let pre_traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
                let costs = self.trial_costs(leaf, &kept, &LUMA, start, true)?;
                (kept, Some((costs, pre_traced)))
            } else {
                (self.mds1(leaf, candidates, LUMA, start)?, None)
            };
            if let [only] = &*candidates {
                if let (Some((_, pre_traced)), Some(trace)) = (pre_costs, &mut self.coder.trace) {
                    trace.settle(
                        pre_traced,
                        [0],
                        (ModeOutcome::Selected, ModeOutcome::Rejected),
                    );
                }
                self.syntax.restore(start)?;
                return Ok((*only, None, None));
            }
            let (costs, traced) = if let Some(both) = pre_costs {
                both
            } else {
                let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
                let candidate = self.preset.full_trials.at(self.coder.context) == 0;
                (
                    self.trial_costs(leaf, &candidates, &LUMA, start, candidate)?,
                    traced,
                )
            };
            let (best_choice, second_choice, winner) = top2_choices(&candidates, &costs)?;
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
            Ok((best_choice, alt.map(|(_, choice)| choice), second_choice))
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
            let (ranked, _) = crate::tx_partition::rank_choice_tx_partitions(
                self.syntax,
                leaf,
                mode_cand,
                (partitions, Some(&part_costs)),
                (self.lambda.sse_per_bit_q16(), max_keep),
                &mut self.coder.scratch[0],
            )?;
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

    #[inline(never)]
    fn choose_palette(
        &mut self,
        leaf: &LeafBlock,
        pal_sizes: &[usize],
        choice: LeafChoice,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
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
        self.best(leaf, &candidates, LUMA, start)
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

fn top2_choices(
    candidates: &[LeafChoice],
    costs: &[u128],
) -> Result<(LeafChoice, Option<LeafChoice>, usize)> {
    let mut best: Option<(u128, LeafChoice)> = None;
    let mut second: Option<(u128, LeafChoice)> = None;
    let mut winner = 0usize;
    for (index, (&choice, &cost)) in candidates.iter().zip(costs).enumerate() {
        if best.is_none_or(|(best_j, _)| cost < best_j) {
            second = best;
            best = Some((cost, choice));
            winner = index;
        } else if second.is_none_or(|(sec_j, _)| cost < sec_j) {
            second = Some((cost, choice));
        }
    }
    let (_, best_choice) = best.ok_or(TileWriterError::Shape("no leaf candidate"))?;
    Ok((best_choice, second.map(|(_, choice)| choice), winner))
}
