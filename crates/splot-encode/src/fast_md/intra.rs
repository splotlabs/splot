// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra, palette, FSC, and IntraBC candidate ranking for `fast_md = 1..=3`.

use super::intra_chroma::best_chroma_mode;
use super::{FastMdInputs, trace_estimated};
use crate::encoder_syntax::{
    ChromaMode, Dip, Direction, Dpcm, FastIntraBlock, IntraMode, IntraModes, IntraTileSyntax,
    IntrabcModes, LeafBlock, LumaModeRates, MotionVector, Mrl, PALETTE_COLORS,
};
use crate::intra_frame::SourceResidualCoder;
use crate::mode_decision::{codable, leaf_rect};
use crate::palette::PaletteSearch;
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::{LeafChoice, ResidualCoder, TileWriterError};
use crate::trace::{LeafCandidate, ModeOutcome, SearchTrace};

/// The intra modes without a diagonal direction. A leaf of an inter frame first
/// scores only some, from the start of the list.
pub(super) const PLAIN_INTRA_MODES: [IntraMode; 7] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Smooth,
    IntraMode::Paeth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
];

/// An intra choice with its luma SATD and the rate of its luma modes in units
/// of SATD.
#[derive(Clone, Copy)]
pub(super) struct ScoredIntra {
    pub(super) choice: LeafChoice,
    pub(super) satd: u64,
    rate: u64,
}

/// The rates of the luma modes of a leaf in units of SATD.
pub(super) struct IntraRates {
    modes: LumaModeRates,
    /// Of [`intra_scale`].
    scale: (Lambda, u64),
}

impl IntraRates {
    pub(super) fn new_for(
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
        leaf: &LeafBlock,
        tools: (bool, bool, bool),
    ) -> crate::tile_writer::Result<Self> {
        Ok(Self {
            modes: syntax.luma_mode_rates_for(leaf, tools)?,
            scale: intra_scale(lambda, leaf.dimensions()?),
        })
    }

    #[cfg(test)]
    pub(super) fn new(
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
        leaf: &LeafBlock,
    ) -> crate::tile_writer::Result<Self> {
        Self::new_for(syntax, lambda, leaf, (true, true, true))
    }

    pub(super) fn satd(&self, modes: IntraModes) -> crate::tile_writer::Result<u64> {
        Ok(satd_rate(self.modes.of(modes)?, self.scale.1))
    }

    pub(super) fn bits(&self, modes: IntraModes) -> crate::tile_writer::Result<Bits> {
        Ok(self.modes.of(modes)?)
    }
}

impl ScoredIntra {
    /// `choice` under a cost that has its rate in it.
    const fn total(choice: LeafChoice, satd: u64) -> Self {
        Self {
            choice,
            satd,
            rate: 0,
        }
    }

    const fn score(&self) -> u64 {
        self.satd.saturating_add(self.rate)
    }

    /// The candidate `modes` of `leaf`, `None` if the leaf cannot code it.
    fn of(
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        modes: IntraModes,
        rates: &IntraRates,
    ) -> crate::tile_writer::Result<Option<Self>> {
        let Some(satd) = codable(intra_luma_satd(syntax, leaf, modes))? else {
            return Ok(None);
        };
        let rate = rates.satd(modes)?;
        let choice = LeafChoice::largest(modes);
        Ok(Some(Self { choice, satd, rate }))
    }
}

/// The best candidate of a list of modes and the best one with a direction.
#[derive(Clone, Copy)]
pub(super) struct IntraScores {
    best: ScoredIntra,
    direction: Option<ScoredIntra>,
}

/// The directions that a fast search takes from the ranking of the source.
const DIRECTIONS: usize = 2;

/// The modes that a fast search scores for a leaf, and the direction of its
/// source.
pub(super) struct FastModes {
    modes: [IntraMode; PLAIN_INTRA_MODES.len() + DIRECTIONS],
    len: usize,
    direction: Option<Direction>,
    primary: Option<IntraMode>,
}

impl FastModes {
    /// [`PLAIN_INTRA_MODES`] and the diagonal ones of the best [`DIRECTIONS`]
    /// of `block`.
    pub(super) fn new(
        syntax: &IntraTileSyntax,
        block: Option<&FastIntraBlock>,
    ) -> crate::tile_writer::Result<Self> {
        let plain = PLAIN_INTRA_MODES.len();
        let mut modes = [IntraMode::Dc; PLAIN_INTRA_MODES.len() + DIRECTIONS];
        modes[..plain].copy_from_slice(&PLAIN_INTRA_MODES);
        let mut len = plain;
        let mut direction = None;
        let mut primary = None;
        let source = block.map(|block| syntax.samples.rank_directions(block));
        if let Some(source) = source.transpose()?.flatten() {
            for mode in &source.plain[..DIRECTIONS] {
                if is_diagonal(*mode) {
                    modes[len] = *mode;
                    len += 1;
                }
            }
            direction = Some(source.exact);
            primary = Some(source.plain[0]);
        }
        Ok(Self {
            modes,
            len,
            direction,
            primary,
        })
    }

    pub(super) const fn primary(&self) -> Option<IntraMode> {
        self.primary
    }

    fn as_slice(&self) -> &[IntraMode] {
        &self.modes[..self.len]
    }
}

/// The intra choice of `leaf`. SATD does not price a palette, a copy with a loss or a residual without a transform, so
/// `screen_cands` gets them and the choice for a trial.
#[inline(never)]
pub(super) fn choose_intra_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    screen_cands: Option<&mut Vec<LeafChoice>>,
) -> crate::tile_writer::Result<LeafChoice> {
    if let Some((y_mode, angle_delta)) = leaf.chroma_part_luma() {
        let base = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let uv_mode = best_chroma_mode(syntax, coder, leaf, base)?;
        let choice = LeafChoice::largest(IntraModes { uv_mode, ..base });
        if let Some(cands) = screen_cands {
            cands.push(choice);
            if inputs.preset.lossless_dpcm && syntax.dpcm_allowed() {
                push_dpcm_candidates(syntax, leaf, LeafChoice::largest(base), false, cands)?;
            }
        }
        return Ok(choice);
    }

    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let mut block = syntax.fast_intra_block(leaf)?;
    let modes = FastModes::new(syntax, block.as_ref())?;
    let ibp = inputs.level < 3 && inputs.preset.intra_rate_rank;
    let rates = IntraRates::new_for(
        syntax,
        lambda,
        leaf,
        (
            inputs.level == 1 && inputs.preset.mrl_trials > 0,
            inputs.preset.dip && inputs.preset.dip_trials > 0,
            inputs.preset.fsc,
        ),
    )?;
    let keep = if inputs.level >= 2 { 2 } else { 0 };
    let trace = coder.trace.as_mut();
    let scores = score_intra_modes(
        syntax,
        trace,
        &rates,
        (leaf, block.as_mut()),
        modes.as_slice(),
        (keep, ibp),
    )?;
    let mut best = scores.best;
    if inputs.level == 1 || !screen_tools {
        let trace = coder.trace.as_mut();
        best = refine_direction(syntax, trace, &rates, leaf, (&scores, modes.direction, ibp))?;
    }

    if inputs.level == 1 && inputs.preset.mrl_trials > 0 {
        let mut dir_bases = [best; 2];
        let mut dir_len = 0usize;
        if best.choice.intra_modes().y_mode.is_directional() {
            dir_bases[0] = best;
            dir_len = 1;
        }
        if usize::from(inputs.preset.mrl_modes) >= 2
            && let Some(dir) = scores.direction
            && dir.choice.intra_modes().y_mode.is_directional()
            && dir_bases[..dir_len].iter().all(|b| b.choice != dir.choice)
            && dir.satd
                <= if inputs.preset.mrl_modes > 2 {
                    best.satd.saturating_mul(2)
                } else {
                    best.satd.saturating_add(best.satd >> 3)
                }
            && dir_len < dir_bases.len()
        {
            dir_bases[dir_len] = dir;
            dir_len += 1;
        }
        if dir_len > 0 {
            let line0_satd = best.satd;
            let start_best = best;
            let traced = coder.trace.as_ref().map_or(0, SearchTrace::len);
            let mut traced_base = false;
            let not_4x4 = leaf.dimensions().is_ok_and(|d| d != (4, 4));
            for (dir_idx, &base) in dir_bases[..dir_len].iter().enumerate() {
                let sec_ok = not_4x4
                    && (dir_idx == 0 || inputs.preset.mrl_modes > 2)
                    && base.satd <= line0_satd.saturating_mul(2);
                let max_idx = if dir_idx == 0 || inputs.preset.mrl_modes > 2 {
                    3u8
                } else {
                    2u8
                };
                let split_sec = dir_idx == 0 && inputs.preset.mrl_modes <= 2;
                let mut best_line_idx = None;
                let mut probe = |index: u8, secondary: bool| -> crate::tile_writer::Result<bool> {
                    let modes = IntraModes {
                        mrl: Mrl { index, secondary },
                        ..base.choice.intra_modes()
                    };
                    if let Some(cand) = ScoredIntra::of(syntax, leaf, modes, &rates)? {
                        if let Some(trace) = &mut coder.trace {
                            trace_satd_probe(
                                trace,
                                leaf,
                                rates.scale,
                                &mut traced_base,
                                (start_best, cand),
                            );
                        }
                        if cand.score() < best.score() {
                            best = cand;
                            return Ok(true);
                        }
                    }
                    Ok(false)
                };
                for index in 1..=max_idx {
                    if probe(index, false)? {
                        best_line_idx = Some(index);
                    }
                    if !split_sec && sec_ok {
                        probe(index, true)?;
                    }
                }
                if split_sec
                    && sec_ok
                    && let Some(index) = best_line_idx
                {
                    probe(index, true)?;
                }
            }
            if traced_base && let Some(trace) = &mut coder.trace {
                trace.settle_unsettled(
                    traced,
                    &[best.choice.into()],
                    (ModeOutcome::Selected, ModeOutcome::Rejected),
                );
            }
        }
    }
    if inputs.preset.dip
        && inputs.preset.dip_trials > 0
        && syntax.dip_allowed(leaf, IntraModes::DC)
        && let Some(ref blk) = block
    {
        best = try_dip_candidates(syntax, blk, (&rates, best))?;
    }
    let (mut choice, best_satd) = (best.choice, best.satd);

    let copy = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd)?;
    if let Some((ibc, _, sse)) = copy
        && (sse == 0 || screen_cands.is_none())
    {
        if let Some(trace) = &mut coder.trace {
            let copy = ScoredIntra::total(ibc, sse);
            trace_satd_pair(trace, leaf, rates.scale, (best, copy), ibc);
        }
        return Ok(ibc);
    }
    if let Some(cands) = screen_cands {
        cands.push(choice);
        cands.extend(copy.map(|(ibc, ..)| ibc));
        if best_satd > 0 {
            push_screen_intra(syntax, coder, inputs, (leaf, block.as_ref(), &modes), cands)?;
        }
        if leaf.has_chroma() {
            for cand in cands.iter_mut() {
                if let Some(m) = cand.intra_modes_mut() {
                    m.uv_mode = best_chroma_mode(syntax, coder, leaf, *m)?;
                }
            }
        }
        if inputs.preset.lossless_dpcm && syntax.dpcm_allowed() {
            let start = cands.len();
            push_dpcm_candidates(syntax, leaf, LeafChoice::DC, true, cands)?;
            if leaf.has_chroma() {
                let luma_dpcm_end = cands.len();
                for cand in &mut cands[start..luma_dpcm_end] {
                    if let Some(m) = cand.intra_modes_mut() {
                        m.uv_mode = best_chroma_mode(syntax, coder, leaf, *m)?;
                    }
                }
                push_dpcm_candidates(syntax, leaf, choice, false, cands)?;
            }
        }
        return Ok(cands[0]);
    }

    maybe_pick_screen_intra(
        syntax,
        coder,
        lambda,
        inputs,
        (leaf, block.as_ref()),
        best_satd,
        &mut choice,
    )?;

    if leaf.has_chroma()
        && let Some(m) = choice.intra_modes_mut()
        && m.palette.is_none()
    {
        m.uv_mode = best_chroma_mode(syntax, coder, leaf, *m)?;
    }
    if inputs.preset.fast_md.at(inputs.context) >= 2
        && inputs.preset.tx_partition_search.at(inputs.context)
        && choice.intra_modes().palette.is_none()
        && !choice.intra_modes().fsc
        && choice.intrabc_modes().is_none()
        && !syntax.dpcm_allowed()
        && best_satd > 0
        && let Ok(parts) = syntax.luma_tx_partitions(leaf)
        && parts.len() >= 2
    {
        let (ranked, _) = crate::tx_partition::rank_choice_tx_partitions(
            syntax,
            leaf,
            choice,
            (&parts, None),
            (lambda.sse_per_bit_q16(), 1),
            &mut coder.scratch[0],
        )?;
        if let Some(&part) = ranked.first() {
            choice.tx_partition = part;
        }
    }
    Ok(choice)
}

/// Scores the 12 derived intra prediction candidates and updates `best`.
#[cold]
#[inline(never)]
fn try_dip_candidates(
    syntax: &mut IntraTileSyntax,
    blk: &FastIntraBlock,
    (rates, mut best): (&IntraRates, ScoredIntra),
) -> crate::tile_writer::Result<ScoredIntra> {
    for (mode, transpose, satd) in syntax.samples.fast_dip_scores(blk)? {
        let modes = IntraModes {
            dip: Some(Dip { mode, transpose }),
            ..IntraModes::DC
        };
        let rate = rates.satd(modes)?;
        let cand = ScoredIntra {
            choice: LeafChoice::largest(modes),
            satd,
            rate,
        };
        if cand.score() < best.score() {
            best = cand;
        }
    }
    Ok(best)
}

/// The best of `first`, the scores of the first `scored` plain modes, the other
/// modes of [`FastModes`] and the angles near the best direction. Only the best
/// of `first` if its SATD is over twice `inter`, that of the best inter choice.
#[inline(never)]
pub(super) fn widen_intra_modes(
    syntax: &mut IntraTileSyntax,
    mut trace: Option<&mut SearchTrace>,
    rates: &IntraRates,
    leaf: &LeafBlock,
    (block, cached_modes): (Option<&mut FastIntraBlock>, Option<&FastModes>),
    (scored, inter, ibp_waip): (usize, Option<u64>, bool),
    first: &IntraScores,
) -> crate::tile_writer::Result<ScoredIntra> {
    if inter.is_some_and(|inter| first.best.satd > inter.saturating_mul(2)) {
        return Ok(first.best);
    }
    let mut scores = *first;
    let mut angle = None;
    if let Some(block) = block {
        let owned_modes;
        let modes = if let Some(modes) = cached_modes {
            modes
        } else {
            owned_modes = FastModes::new(syntax, Some(block))?;
            &owned_modes
        };
        angle = modes.direction;
        let others = &modes.as_slice()[scored..];
        let other = score_intra_modes(
            syntax,
            trace.as_deref_mut(),
            rates,
            (leaf, Some(block)),
            others,
            (2, ibp_waip),
        )?;
        if other.best.score() < first.best.score() {
            scores.best = other.best;
        }
        let directions = [first.direction, other.direction].into_iter().flatten();
        scores.direction = directions.min_by_key(ScoredIntra::score);
        if let Some(trace) = trace.as_deref_mut() {
            let pair = (first.best, other.best);
            trace_satd_pair(trace, leaf, rates.scale, pair, scores.best.choice);
        }
    }
    refine_direction(syntax, trace, rates, leaf, (&scores, angle, ibp_waip))
}

/// The best of `scores` and of the directions near the better one of its best
/// direction and `angle`, that of the source: the steps go to one side while the
/// score falls, to the upper one only after no gain on the lower. The modes
/// without an angle delta are over 20 degrees apart, so a direction that no such
/// mode hits scores behind DC. It is refined if it is at most an eighth behind.
fn refine_direction(
    syntax: &mut IntraTileSyntax,
    trace: Option<&mut SearchTrace>,
    rates: &IntraRates,
    leaf: &LeafBlock,
    (scores, angle, ibp_waip): (&IntraScores, Option<Direction>, bool),
) -> crate::tile_writer::Result<ScoredIntra> {
    if ibp_waip {
        refine_direction_ibp(syntax, trace, rates, leaf, (scores, angle))
    } else {
        refine_direction_impl::<false>(syntax, trace, rates, leaf, (scores, angle))
    }
}

/// Direction refinement with IBP parity steps and WAIP wraparound.
#[cold]
#[inline(never)]
fn refine_direction_ibp(
    syntax: &mut IntraTileSyntax,
    trace: Option<&mut SearchTrace>,
    rates: &IntraRates,
    leaf: &LeafBlock,
    pair: (&IntraScores, Option<Direction>),
) -> crate::tile_writer::Result<ScoredIntra> {
    refine_direction_impl::<true>(syntax, trace, rates, leaf, pair)
}

fn refine_direction_impl<const IBP_WAIP: bool>(
    syntax: &mut IntraTileSyntax,
    mut trace: Option<&mut SearchTrace>,
    rates: &IntraRates,
    leaf: &LeafBlock,
    (scores, angle): (&IntraScores, Option<Direction>),
) -> crate::tile_writer::Result<ScoredIntra> {
    let mut best = scores.best;
    let traced = trace.as_ref().map_or(0, |t| t.len());
    let mut traced_base = false;
    let (w, h) = if IBP_WAIP { leaf.dimensions()? } else { (0, 0) };
    let enable_ibp = IBP_WAIP && syntax.ibp_enabled() && (w, h) != (4, 4);
    let wrap_waip = IBP_WAIP && (w >= 2 * h || h >= 2 * w);
    let is_ibp_odd = |dir: Direction| {
        enable_ibp && dir.mode().1.rem_euclid(2) != 0 && {
            let p = dir.p_angle(w, h);
            !(90..=180).contains(&p)
        }
    };
    let mut nearest = scores
        .direction
        .and_then(|scored| Some((scored, Direction::of(scored.choice.intra_modes().y_mode)?)));
    let mut tried = if IBP_WAIP {
        nearest.map_or(0u64, |(_, d)| 1u64 << d.index())
    } else {
        0
    };
    let mut score = |syntax: &mut IntraTileSyntax, direction: Direction| {
        if IBP_WAIP {
            let mask = 1u64 << direction.index();
            if tried & mask != 0 {
                return Ok::<_, TileWriterError>(None);
            }
            tried |= mask;
        }
        let (y_mode, angle_delta) = direction.mode();
        let modes = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let scored = ScoredIntra::of(syntax, leaf, modes, rates)?;
        if let (Some(trace), Some(scored)) = (trace.as_deref_mut(), scored) {
            trace_satd_probe(
                trace,
                leaf,
                rates.scale,
                &mut traced_base,
                (scores.best, scored),
            );
        }
        Ok(scored)
    };
    if !IBP_WAIP {
        if let Some(angle) = angle
            && nearest.is_none_or(|(_, direction)| direction != angle)
            && let Some(scored) = score(syntax, angle)?
            && nearest.is_none_or(|(near, _)| scored.score() < near.score())
        {
            nearest = Some((scored, angle));
        }
    } else if let Some(angle) = angle {
        let mut try_seed = |seed: Direction| -> crate::tile_writer::Result<()> {
            if let Some(scored) = score(syntax, seed)?
                && nearest.is_none_or(|(near, _)| scored.score() < near.score())
            {
                nearest = Some((scored, seed));
            }
            Ok(())
        };
        try_seed(angle)?;
        if is_ibp_odd(angle) {
            for side in [-1i8, 1] {
                if let Some(even) = angle.next_wrapped(side, wrap_waip) {
                    try_seed(even)?;
                }
            }
        }
    }
    if let Some((mut near, start)) = nearest
        && near.score() <= best.score().saturating_mul(9) / 8
    {
        for side in [-1i8, 1] {
            let mut at = start;
            let mut steps = 0usize;
            while (!IBP_WAIP || steps < 56)
                && let Some(next) = at.next_wrapped(side, wrap_waip)
            {
                if IBP_WAIP {
                    steps += 1;
                }
                if let Some(scored) = score(syntax, next)?
                    && scored.score() < near.score()
                {
                    (near, at) = (scored, next);
                    continue;
                }
                if is_ibp_odd(next)
                    && let Some(even) = next.next_wrapped(side, wrap_waip)
                    && let Some(scored) = score(syntax, even)?
                    && scored.score() < near.score()
                {
                    steps += 1;
                    (near, at) = (scored, even);
                    continue;
                }
                break;
            }
            if at != start {
                break;
            }
        }
        if near.score() < best.score() {
            best = near;
        }
    }
    if traced_base && let Some(trace) = trace {
        trace.settle_unsettled(
            traced,
            &[best.choice.into()],
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
    Ok(best)
}

/// The score scale of the intra search on a block: SATD tiles of side 8 (or 4)
/// scale each coefficient by their side.
pub(super) fn intra_scale(lambda: Lambda, (w, h): (usize, usize)) -> (Lambda, u64) {
    let rate_scale = crate::kernels::satd_tile(w, h);
    (lambda, rate_scale * lambda.sse_per_bit_q16().isqrt())
}

/// Appends surviving DPCM `V_PRED`/`H_PRED` candidates of `leaf` over `base`
/// onto `out`, enforcing § 5.20.5.5 / § 5.20.5.6 tool exclusions.
pub(crate) fn push_dpcm_candidates(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    base: LeafChoice,
    luma: bool,
    out: &mut Vec<LeafChoice>,
) -> crate::tile_writer::Result<()> {
    let keep = syntax.dpcm_screen_directions(leaf, luma)?;
    for (ok, mode) in keep
        .into_iter()
        .zip([IntraMode::Vertical, IntraMode::Horizontal])
    {
        if !ok {
            continue;
        }
        let (m, d) = (base.intra_modes(), base.dpcm());
        let (modes, dpcm) = if luma {
            (
                IntraModes {
                    y_mode: mode,
                    angle_delta: 0,
                    mrl: Mrl::OFF,
                    dip: None,
                    palette: None,
                    fsc: false,
                    ..m
                },
                Dpcm { y: true, ..d },
            )
        } else {
            (
                IntraModes {
                    uv_mode: ChromaMode::Intra(mode),
                    ..m
                },
                Dpcm { uv: true, ..d },
            )
        };
        let cand = base.with_modes(modes).with_dpcm(dpcm);
        if !out.contains(&cand) {
            out.push(cand);
        }
    }
    Ok(())
}

/// Records the SATD probe `cand` of a refinement, and before the first probe
/// the refinement's best candidate `best`, which is then still its start.
#[cold]
#[inline(never)]
fn trace_satd_probe(
    trace: &mut SearchTrace,
    leaf: &LeafBlock,
    scale: (Lambda, u64),
    traced_base: &mut bool,
    (best, cand): (ScoredIntra, ScoredIntra),
) {
    let mut record = |scored: ScoredIntra| {
        let score = (scored.satd, scored.rate);
        trace_estimated(trace, leaf, scale, 0..1, scored.choice, score);
    };
    if !*traced_base {
        record(best);
        *traced_base = true;
    }
    record(cand);
}

/// Records two candidates that the search compared, and the outcome for
/// `winner`.
#[cold]
#[inline(never)]
fn trace_satd_pair(
    trace: &mut SearchTrace,
    leaf: &LeafBlock,
    scale: (Lambda, u64),
    (first, second): (ScoredIntra, ScoredIntra),
    winner: LeafChoice,
) {
    let from = trace.len();
    for scored in [first, second] {
        let score = (scored.satd, scored.rate);
        trace_estimated(trace, leaf, scale, 0..1, scored.choice, score);
    }
    trace.settle_unsettled(
        from,
        &[winner.into()],
        (ModeOutcome::Selected, ModeOutcome::Rejected),
    );
}

/// Adds the candidates of `leaf` that code text without a transform to
/// `cands`: FSC with the mode of the best SAD and with the mode of `cands[0]`,
/// and palettes of 8, 4 and 2 colors.
fn push_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    (leaf, block, modes): (&LeafBlock, Option<&FastIntraBlock>, &FastModes),
    cands: &mut Vec<LeafChoice>,
) -> crate::tile_writer::Result<()> {
    if inputs.preset.fsc && syntax.fsc_allowed(leaf) {
        let mut sad_mode = IntraMode::Dc;
        if let Some(block) = block {
            let samples = &mut syntax.samples;
            let costs = samples.fast_intra_costs(block, modes.as_slice(), true)?;
            let least = modes
                .as_slice()
                .iter()
                .copied()
                .min_by_key(|&mode| costs[mode as usize]);
            sad_mode = least.unwrap_or(sad_mode);
        }
        let satd_mode = cands[0].intra_modes().y_mode;
        for y_mode in [sad_mode, satd_mode] {
            let cand = LeafChoice::largest(IntraModes {
                y_mode,
                fsc: true,
                ..IntraModes::DC
            });
            if !cands.contains(&cand) {
                cands.push(cand);
            }
        }
    }
    let distinct = if inputs.preset.palette && syntax.palette_allowed(leaf) {
        let palette = &mut coder.palette;
        palette.count_for_depth(&syntax.samples, leaf, coder.bit_depth)?
    } else {
        0
    };
    if !PaletteSearch::trial_sizes(distinct).is_empty() {
        for size in [PALETTE_COLORS, 4, 2] {
            if let Some(pal) = coder.palette.palette(size) {
                let cand = LeafChoice::largest(IntraModes {
                    palette: Some(pal),
                    fsc: !coder.lossless && inputs.preset.fsc && syntax.fsc_allowed(leaf),
                    ..IntraModes::DC
                });
                if !cands.contains(&cand) {
                    cands.push(cand);
                }
            }
        }
    }
    Ok(())
}

#[inline(never)]
pub(super) fn try_intrabc_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    best_satd: u64,
) -> crate::tile_writer::Result<Option<(LeafChoice, RdCost, u64)>> {
    let Some(search) = coder.intrabc else {
        return Ok(None);
    };
    let rect = leaf_rect(leaf)?;
    let (_, _, w, h) = rect;
    let area = (w * h) as u64;
    if inputs.level >= 2 && best_satd == 0 {
        return Ok(None);
    }
    let small = inputs.preset.intrabc_small;
    let force_integer_mv = syntax.intrabc_force_integer_mv();
    let morph_coded = syntax.intrabc_morph_coded();
    let avail = (
        leaf.row4() > syntax.tile_ranges().0.start,
        leaf.col4() > syntax.tile_ranges().1.start,
    );
    let bd = coder.bit_depth;
    let bd_shift = 2 * u32::from(bd.bits() - 8);
    let tol_bd = area << bd_shift;
    let lambda = coder.lambda;
    let refs = if syntax.intrabc_allowed(leaf) {
        syntax.intrabc_stack(leaf)?
    } else {
        return Ok(None);
    };

    let Some((samples, checker)) = syntax.intrabc_samples_and_checker(leaf) else {
        return Ok(None);
    };
    let valid = |[row, col]: [i32; 2]| checker.valid(MotionVector { row, col });

    let mut best = if inputs.level >= 2 {
        samples.bv_search(search, rect, &valid, small, None)?
    } else {
        let seeds = samples.bv_candidates(
            search,
            rect,
            &valid,
            (small, 4, force_integer_mv),
            (&refs, lambda),
            tol_bd,
        )?;
        let mut best = seeds.first().copied();
        if best.is_none_or(|(_, s)| s > tol_bd)
            && (small || (w >= 8 && h >= 8))
            && let Some(step) =
                samples.bv_step_search(search, rect, &valid, (&refs, lambda), best.map(|s| s.0))?
        {
            let step_better = best.is_none_or(|(bmv, bsse)| {
                crate::intrabc::approx_bv_rd(step.0, step.1, &refs, lambda)
                    < crate::intrabc::approx_bv_rd(bmv, bsse, &refs, lambda)
            });
            if step_better {
                best = Some(step);
            }
        }
        best
    };
    if inputs.preset.intrabc_subpel
        && !force_integer_mv
        && inputs.level <= 1
        && area <= 4096
        && let Some(b) = best
        && b.1 > 0
    {
        best = Some(samples.bv_refine_rd(
            rect,
            &valid,
            b,
            Some((&refs, lambda, Bits::whole(1))),
            1,
        )?);
    }

    let mut chosen = best.map(|(mv, sse)| (mv, sse, false));
    if inputs.preset.intrabc_morph && morph_coded && chosen.is_none_or(|(_, s, _)| s > 0) {
        let morph_valid = |[row, col]: [i32; 2]| valid([row, col]) && valid([row - 8, col - 8]);
        let mut morph_probes = [None; 2];
        let mut np = 0usize;
        if let Some((mv, _, _)) = chosen
            && morph_valid(mv)
        {
            morph_probes[np] = Some(mv);
            np += 1;
        }
        if chosen.is_none_or(|(_, s, _)| s > tol_bd)
            && let Some((mv, _)) =
                samples.bv_search_morph(search, rect, &morph_valid, small, Some((&refs, lambda)))?
            && !morph_probes[..np].contains(&Some(mv))
        {
            morph_probes[np] = Some(mv);
            np += 1;
        }
        for mv in morph_probes[..np].iter().flatten().copied() {
            if let Some(cand) = samples.bv_morph_eval(rect, mv, avail)?
                && cand.passes_gate(bd, lambda)
            {
                let morph_cost = |mv: [i32; 2], sse: u64, is_morph: bool| {
                    RdCost {
                        distortion: sse,
                        rate: Bits::whole(if is_morph { 2 } else { 0 }),
                    }
                    .cost(lambda)
                        + crate::intrabc::approx_bv_rd(mv, 0, &refs, lambda)
                };
                let mj = morph_cost(cand.bv, cand.morph_sse, true);
                let beats =
                    chosen.is_none_or(|(cmv, csse, cmorph)| mj < morph_cost(cmv, csse, cmorph));
                if beats {
                    chosen = Some((cand.bv, cand.morph_sse, true));
                }
            }
        }
    }

    let Some(([row, col], eff_sse, morph)) = chosen else {
        return Ok(None);
    };
    let bv = MotionVector { row, col };
    let drl = crate::intrabc::nearest_drl(bv, &refs);
    let bvd_bits = refs
        .get(drl)
        .map_or(8, |&r| crate::intrabc::approx_bvd_bits(bv, r));
    let frac_bit = u32::from((bv.row | bv.col) & 7 != 0);
    let morph_bits = if morph { 2 } else { 0 };
    let ibc_rate = Bits::whole(bvd_bits + (drl as u32) * 2 + 2 + frac_bit + morph_bits);
    let ibc_cost = RdCost {
        distortion: eff_sse,
        rate: ibc_rate,
    };
    let j_intra_est = if best_satd == u64::MAX {
        RdCost {
            distortion: area.saturating_mul(64 << bd_shift),
            rate: Bits::whole(8),
        }
        .cost(lambda)
    } else {
        RdCost {
            distortion: lambda.residual_estimate(best_satd, (w.ilog2(), h.ilog2())),
            rate: Bits::whole(4),
        }
        .cost(lambda)
    };
    let satd_gate = eff_sse <= (area << bd_shift) * 8
        && eff_sse.saturating_mul(32) < best_satd.saturating_mul(best_satd);
    let ibc_ok = if inputs.level >= 2 {
        eff_sse == 0 || satd_gate
    } else {
        eff_sse == 0 || ibc_cost.cost(lambda) < j_intra_est
    };
    if !ibc_ok {
        return Ok(None);
    }
    let ibc = LeafChoice::intrabc(IntrabcModes { bv, drl, morph });
    Ok(Some((ibc, ibc_cost, eff_sse)))
}

#[inline(never)]
pub(super) fn maybe_pick_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    (leaf, block): (&LeafBlock, Option<&FastIntraBlock>),
    best_satd: u64,
    choice: &mut LeafChoice,
) -> crate::tile_writer::Result<Option<u64>> {
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    let scale_shift = u32::from(coder.bit_depth.bits()).saturating_sub(8);
    let mut picked_satd = None;
    let allow_pal_here = inputs.level < 2
        || (!syntax.inter_frame() && w.max(h) <= 64)
        || (w.max(h) <= 32 && best_satd > (area >> 1));
    let distinct = if inputs.preset.palette && allow_pal_here && syntax.palette_allowed(leaf) {
        coder
            .palette
            .count_for_depth(&syntax.samples, leaf, coder.bit_depth)?
    } else {
        0
    };
    if distinct >= 2 {
        if distinct <= PALETTE_COLORS
            && best_satd > ((distinct as u64) * 8) << scale_shift
            && let Some(pal) = coder.palette.palette(distinct)
        {
            let modes = IntraModes {
                palette: Some(pal),
                ..IntraModes::DC
            };
            if let Some(trace) = &mut coder.trace {
                let palette = choice.with_modes(modes);
                let pair = (
                    ScoredIntra::total(*choice, best_satd),
                    ScoredIntra::total(palette, ((distinct as u64) * 8) << scale_shift),
                );
                trace_satd_pair(
                    trace,
                    leaf,
                    intra_scale(lambda, leaf.dimensions()?),
                    pair,
                    palette,
                );
            }
            *choice = choice.with_modes(modes);
            picked_satd = Some(((distinct as u64) * 4) << scale_shift);
        } else if (inputs.level < 2 || (!syntax.inter_frame() && w.max(h) <= 32))
            && distinct <= if inputs.level >= 2 { 32 } else { 64 }
            && best_satd > (area * 3) << scale_shift
            && choice.intra_modes().angle_delta == 0
            && let Some(block) = block
        {
            let mode = choice.intra_modes().y_mode;
            let costs = syntax.samples.fast_intra_costs(block, &[mode], true)?;
            let intra_sad = costs[mode as usize];
            let mut best_pal: Option<(u64, crate::encoder_syntax::Palette, u64)> = None;
            let sizes: &[usize] = if inputs.level >= 2 {
                &[PALETTE_COLORS]
            } else {
                PaletteSearch::trial_sizes(distinct)
            };
            let mut prev_size = 0usize;
            for &raw_size in sizes {
                let size = raw_size.min(distinct);
                if size == prev_size || size < 2 {
                    continue;
                }
                prev_size = size;
                let Some(pal) = coder.palette.palette(size) else {
                    continue;
                };
                let pal_sad = coder.palette.sad(&pal);
                let k = pal.colors().len() as u64;
                let pal_cost = pal_sad.saturating_add((k * 24) << scale_shift);
                if best_pal.is_none_or(|(bc, ..)| pal_cost < bc) {
                    best_pal = Some((pal_cost, pal, pal_sad));
                }
            }
            if let Some((_, pal, pal_sad)) = best_pal {
                let k = pal.colors().len() as u64;
                let pal_gate = pal_sad.saturating_add((k * 24) << scale_shift);
                let modes = IntraModes {
                    palette: Some(pal),
                    ..IntraModes::DC
                };
                if let Some(trace) = &mut coder.trace {
                    let palette = choice.with_modes(modes);
                    let winner = if pal_gate < intra_sad {
                        palette
                    } else {
                        *choice
                    };
                    let pair = (
                        ScoredIntra::total(*choice, intra_sad),
                        ScoredIntra::total(palette, pal_gate),
                    );
                    trace_satd_pair(
                        trace,
                        leaf,
                        intra_scale(lambda, leaf.dimensions()?),
                        pair,
                        winner,
                    );
                }
                if pal_gate < intra_sad {
                    *choice = choice.with_modes(modes);
                    picked_satd = Some(pal_sad.saturating_add((k * 16) << scale_shift));
                }
            }
        }
    }

    if choice.intra_modes().palette.is_none()
        && (inputs.preset.fsc || inputs.preset.idtx_intra)
        && syntax.fsc_allowed(leaf)
        && best_satd
            > area
                * if inputs.level >= 2 && syntax.inter_frame() {
                    2
                } else if inputs.level >= 2 {
                    4
                } else {
                    2
                }
        && (inputs.level < 2 || w.max(h) <= 32)
    {
        let dct_modes = choice.intra_modes();
        let fsc_modes = IntraModes {
            fsc: true,
            ..dct_modes
        };
        if inputs.level >= 2 {
            let fast_eval = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes|
             -> crate::tile_writer::Result<Option<(bool, u64)>> {
                let blocks = syntax.plan_leaf(leaf, modes)?;
                let Some(&tx) = blocks.first().filter(|t| t.plane == 0) else {
                    return Ok(None);
                };
                syntax.predict(0)?;
                let prev_cand = coder.candidate;
                coder.candidate = true;
                let coded = coder.code(syntax, &tx);
                coder.candidate = prev_cand;
                let d = coded?;
                let mut nz = 0u64;
                let mut mag = 0u64;
                for &v in &d.levels {
                    if v != 0 {
                        nz += 1;
                        mag += u64::from(v.unsigned_abs());
                    }
                }
                Ok(Some((d.levels.is_empty(), nz * 6 + mag)))
            };
            if let Some((dct_empty, c_dct)) =
                codable(fast_eval(syntax, coder, dct_modes))?.flatten()
                && !dct_empty
                && let Some((_, c_fsc)) = codable(fast_eval(syntax, coder, fsc_modes))?.flatten()
                && c_fsc.saturating_add(4) < c_dct
            {
                *choice = choice.with_modes(fsc_modes);
                picked_satd = Some((best_satd * 3) / 4);
            }
        } else {
            let eval_mode = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes|
             -> crate::tile_writer::Result<Option<u128>> {
                let blocks = syntax.plan_leaf(leaf, modes)?;
                let Some(&tx) = blocks.first().filter(|t| t.plane == 0) else {
                    return Ok(None);
                };
                syntax.predict(0)?;
                let d = coder.code(syntax, &tx)?;
                coder.luma_cost(syntax, &tx, (&d.levels, None), (u128::MAX, None))
            };
            if let (Some(c_dct), Some(c_fsc)) = (
                codable(eval_mode(syntax, coder, dct_modes))?.flatten(),
                codable(eval_mode(syntax, coder, fsc_modes))?.flatten(),
            ) && c_fsc < c_dct
            {
                *choice = choice.with_modes(fsc_modes);
                picked_satd = Some((best_satd * 3) / 4);
            }
        }
    }
    Ok(picked_satd)
}

const fn is_diagonal(y_mode: IntraMode) -> bool {
    y_mode.is_directional() && !matches!(y_mode, IntraMode::Vertical | IntraMode::Horizontal)
}

/// `bits` in units of SATD, one bit in `per_bit_q8` of them.
pub(super) const fn satd_rate(bits: Bits, per_bit_q8: u64) -> u64 {
    (bits.0 * per_bit_q8) >> 16
}

/// Records one pass of [`score_intra_modes`] over `modes` from its `costs`:
/// the modes `kept` advance to the next pass, or the first is selected.
#[cold]
#[inline(never)]
fn trace_intra_pass(
    trace: &mut SearchTrace,
    leaf: &LeafBlock,
    scale: (Lambda, u64),
    modes: &[IntraMode],
    (costs, bits): (&[u64; 13], &[Bits; 13]),
    kept: &[IntraMode],
) {
    let from = trace.len();
    for &y_mode in modes {
        let choice = LeafChoice::largest(IntraModes {
            y_mode,
            ..IntraModes::DC
        });
        let rate = satd_rate(bits[y_mode as usize], scale.1);
        let score = (costs[y_mode as usize], rate);
        trace_estimated(trace, leaf, scale, 0..1, choice, score);
    }
    let winners: Vec<LeafCandidate> = kept
        .iter()
        .map(|&y_mode| {
            LeafChoice::largest(IntraModes {
                y_mode,
                ..IntraModes::DC
            })
            .into()
        })
        .collect();
    let outcomes = if kept.len() > 1 {
        (ModeOutcome::Advanced, ModeOutcome::Pruned)
    } else {
        (ModeOutcome::Selected, ModeOutcome::Rejected)
    };
    trace.settle_unsettled(from, &winners, outcomes);
}

/// The best modes of `modes_list` by SATD and rate. With
/// `keep` above 0, a list of more than two modes first drops all but the best
/// `keep`, at most 2, by SAD. The fast prediction of a diagonal mode has no edge
/// filter and no second edge, which puts its SATD up to 40% too high, so the
/// real prediction gives the SATD of these modes.
#[inline(never)]
pub(super) fn score_intra_modes(
    syntax: &mut IntraTileSyntax,
    mut trace: Option<&mut SearchTrace>,
    rates: &IntraRates,
    (leaf, mut block): (&LeafBlock, Option<&mut FastIntraBlock>),
    modes_list: &[IntraMode],
    (keep, ibp): (usize, bool),
) -> crate::tile_writer::Result<IntraScores> {
    use IntraMode::{Dc, Horizontal, Paeth, Vertical};
    let shortlist = keep > 0 && block.is_some() && modes_list.len() > 2;
    let mut bits = [Bits::default(); 13];
    for &y_mode in modes_list {
        let modes = IntraModes {
            y_mode,
            ..IntraModes::DC
        };
        bits[y_mode as usize] = rates.modes.of(modes)?;
    }
    let mut fast_costs =
        |samples: &mut crate::encoder_syntax::Samples, modes: &[IntraMode], sad| {
            let Some(blk) = block.as_deref_mut() else {
                return Ok(None);
            };
            let prev = blk.enable_ibp;
            blk.enable_ibp = prev && ibp;
            let res = samples.fast_intra_costs(blk, modes, sad);
            blk.enable_ibp = prev;
            res.map(Some)
        };
    let mut rank = |modes: &[IntraMode],
                    sad: bool,
                    keep: usize,
                    mut trace: Option<&mut SearchTrace>|
     -> crate::tile_writer::Result<_> {
        let per_bit_q8 = rates.scale.1 >> u32::from(sad);
        let costs = if sad {
            fast_costs(&mut syntax.samples, modes, true)?
        } else {
            let (mut plain, mut len) = ([Dc; 13], 0);
            for mode in modes.iter().filter(|mode| !is_diagonal(**mode)) {
                plain[len] = *mode;
                len += 1;
            }
            if let Some(mut costs) = fast_costs(&mut syntax.samples, &plain[..len], false)? {
                for &y_mode in modes.iter().filter(|mode| is_diagonal(**mode)) {
                    let modes = IntraModes {
                        y_mode,
                        ..IntraModes::DC
                    };
                    let satd = codable(intra_luma_satd(syntax, leaf, modes))?;
                    costs[y_mode as usize] = satd.unwrap_or(u64::MAX);
                }
                Some(costs)
            } else {
                None
            }
        };
        let traced = if costs.is_none() {
            trace.as_ref().map_or(0, |t| t.len())
        } else {
            0
        };
        let mut top = [(u64::MAX, 0, Dc); 2];
        let mut direction = (u64::MAX, 0, Dc);
        for &y_mode in modes {
            let rate = satd_rate(bits[y_mode as usize], per_bit_q8);
            let cost = if let Some(costs) = &costs {
                costs[y_mode as usize]
            } else {
                if modes_list.len() > 4 && !matches!(y_mode, Dc | Vertical | Horizontal | Paeth) {
                    continue;
                }
                let modes = IntraModes {
                    y_mode,
                    ..IntraModes::DC
                };
                let Some(cost) = codable(intra_luma_satd(syntax, leaf, modes))? else {
                    continue;
                };
                if let Some(trace) = trace.as_deref_mut() {
                    let choice = LeafChoice::largest(modes);
                    let weight = (rates.scale.0, per_bit_q8);
                    trace_estimated(trace, leaf, weight, 0..1, choice, (cost, rate));
                }
                cost
            };
            let score = cost.saturating_add(rate);
            let item = (score, cost, y_mode);
            if score < top[0].0 {
                top = [item, top[0]];
            } else if sad && score < top[1].0 {
                top[1] = item;
            }
            if y_mode.is_directional() && score < direction.0 {
                direction = item;
            }
        }
        if let Some(trace) = trace {
            if let Some(costs) = &costs {
                if modes.len() > 1 {
                    let kept = top.map(|(.., mode)| mode);
                    let weight = (rates.scale.0, per_bit_q8);
                    trace_intra_pass(trace, leaf, weight, modes, (costs, &bits), &kept[..keep]);
                }
            } else if top[0].0 != u64::MAX {
                let winner = LeafChoice::largest(IntraModes {
                    y_mode: top[0].2,
                    ..IntraModes::DC
                });
                trace.settle_unsettled(
                    traced,
                    &[winner.into()],
                    (ModeOutcome::Selected, ModeOutcome::Rejected),
                );
            }
        }
        Ok((top, direction))
    };
    let selected;
    let candidates = if shortlist {
        let (top, _) = rank(modes_list, true, keep, trace.as_deref_mut())?;
        selected = top.map(|(.., mode)| mode);
        &selected[..keep]
    } else {
        modes_list
    };
    let (top, direction) = rank(candidates, false, 1, trace)?;
    let [best, direction] = [top[0], direction].map(|(score, satd, y_mode)| {
        let modes = IntraModes {
            y_mode,
            ..IntraModes::DC
        };
        (score < u64::MAX).then(|| ScoredIntra {
            choice: LeafChoice::largest(modes),
            satd,
            rate: score - satd,
        })
    });
    let best = best.ok_or(TileWriterError::Shape("no intra mode"))?;
    Ok(IntraScores { best, direction })
}

/// Luma prediction SATD of `leaf` under `modes`, scaled to the 8x8 tile
/// basis of inter SATD when a lossless `>= 8x8` leaf is split into 4x4 units.
pub(super) fn intra_luma_satd(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: IntraModes,
) -> crate::tile_writer::Result<u64> {
    let (w, h) = leaf.dimensions()?;
    let scale_4x4 = syntax.is_lossless() && w.min(h) >= 8;
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let mut satd = 0u64;
    for (index, tx) in blocks.iter().enumerate() {
        if tx.plane == 0 {
            syntax.predict(index)?;
            let unit = syntax.samples.block_satd(tx)?;
            let shift = u32::from(scale_4x4 && tx.tx_size == 0);
            satd = satd.saturating_add(unit << shift);
        }
    }
    Ok(satd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{EncoderReferences, Partition, PartitionNode, Samples};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::padded_source::Source;
    use crate::test_support::{
        Rng, assert_same_samples, decode, encode_units, moving_frames, raw_bytes,
    };
    use crate::tile_writer::INTRA_MODES;
    use crate::{BitDepth, Config, PixelFormat, Preset, RateControlMode, SourceFrame};
    use splot_core::headers::frame::TxMode;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::PlaneId;

    fn test_syntax(qindex: u32, tx_mode: TxMode, luma: &[u16]) -> IntraTileSyntax {
        let source = Samples::with_luma(luma, 64, BitDepth::Eight).source();
        syntax_of(&source, ChromaFormatIdc::Monochrome, qindex, tx_mode)
    }

    fn syntax_of(
        source: &Source,
        chroma: ChromaFormatIdc,
        qindex: u32,
        tx_mode: TxMode,
    ) -> IntraTileSyntax {
        syntax_with_tools(
            source,
            chroma,
            qindex,
            tx_mode,
            EncoderToolFlags {
                mrls: true,
                cfl: true,
                ..EncoderToolFlags::default()
            },
        )
    }

    fn syntax_with_tools(
        source: &Source,
        chroma: ChromaFormatIdc,
        qindex: u32,
        tx_mode: TxMode,
        tools: EncoderToolFlags,
    ) -> IntraTileSyntax {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma,
            sb_size: SuperblockSize::Block64x64,
            tools,
        })
        .unwrap();
        let tx = KeyFrameTxParams {
            tx_mode,
            ..KeyFrameTxParams::default()
        };
        let core = build_key_frame_header(
            &seq,
            qindex,
            0,
            &FrameFilterParams::default(),
            tx,
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        syntax.samples.set_source(source).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        syntax
    }

    fn leaf_of_size(syntax: &IntraTileSyntax, target_w: usize, target_h: usize) -> LeafBlock {
        let mut node: PartitionNode = syntax.superblock_root(0, 0);
        loop {
            let (w, h) = node.dimensions().unwrap();
            if (w, h) == (target_w, target_h) {
                return syntax.leaf(node).unwrap();
            }
            let part = if w > target_w && (w >= h || h == target_h) {
                Partition::Vert
            } else {
                Partition::Horz
            };
            node = syntax.children(node, part).unwrap()[0];
        }
    }

    fn raw_luma_satd(syntax: &mut IntraTileSyntax, leaf: &LeafBlock) -> u64 {
        let blocks = syntax.plan_leaf(leaf, IntraModes::DC).unwrap();
        let mut sum = 0u64;
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane == 0 {
                syntax.predict(index).unwrap();
                sum += syntax.samples.block_satd(tx).unwrap();
            }
        }
        sum
    }

    #[test]
    fn lossless_intra_luma_satd_matches_inter_tile_scale() {
        let mut rng = Rng::new(42);
        let luma: Vec<u16> = (0..64 * 64).map(|_| (64 + rng.below(129)) as u16).collect();

        let sizes = [(16, 16), (8, 8), (8, 16), (16, 8), (4, 8), (8, 4), (4, 4)];

        let mut lossless = test_syntax(0, TxMode::Only4x4, &luma);
        for (w, h) in sizes {
            let leaf = leaf_of_size(&lossless, w, h);
            assert_eq!(leaf.dimensions().unwrap(), (w, h));
            let satd = intra_luma_satd(&mut lossless, &leaf, IntraModes::DC).unwrap();
            let raw = raw_luma_satd(&mut lossless, &leaf);
            let whole = lossless.samples.luma_satd((0, 0, w, h)).unwrap();
            if w.min(h) >= 8 {
                assert_eq!(satd, raw * 2, "lossless {w}x{h} must double 4x4 SATD sum");
                assert!(
                    satd * 5 >= whole * 4 && satd * 4 <= whole * 5,
                    "lossless {w}x{h}: scaled={satd} vs whole={whole}"
                );
            } else {
                assert_eq!(satd, raw, "lossless {w}x{h} must not double 4x4 SATD");
                assert_eq!(satd, whole, "lossless {w}x{h} must match 4x4 tile SATD");
            }
        }

        let mut lossy = test_syntax(96, TxMode::Select, &luma);
        for (w, h) in [(16, 16), (8, 8), (8, 16), (4, 8)] {
            let leaf = leaf_of_size(&lossy, w, h);
            assert_eq!(leaf.dimensions().unwrap(), (w, h));
            let satd = intra_luma_satd(&mut lossy, &leaf, IntraModes::DC).unwrap();
            let whole = lossy.samples.luma_satd((0, 0, w, h)).unwrap();
            assert_eq!(satd, whole, "lossy {w}x{h} SATD must stay unscaled");
        }
    }

    /// Next to coded directions, the rate of a mode is what the writer takes for
    /// it, but for the symbols that each mode has.
    #[test]
    fn luma_mode_rates_are_those_of_the_writer() {
        let mut syntax = test_syntax(120, TxMode::Select, &[128; 64 * 64]);
        let quarter = |syntax: &IntraTileSyntax, row: usize, col: usize| {
            let half = syntax
                .children(syntax.superblock_root(0, 0), Partition::Horz)
                .unwrap()[row];
            syntax
                .leaf(syntax.children(half, Partition::Vert).unwrap()[col])
                .unwrap()
        };
        let mode = |y_mode, angle_delta| IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        for (row, col, modes) in [
            (0, 1, mode(IntraMode::D113, -2)),
            (1, 0, mode(IntraMode::D203, 3)),
        ] {
            let leaf = quarter(&syntax, row, col);
            syntax.publish_intra_leaf(&leaf, modes).unwrap();
        }
        let mut indexes = std::collections::BTreeSet::new();
        for (row, col) in [(0, 0), (0, 1), (1, 1)] {
            let leaf = quarter(&syntax, row, col);
            let rates = syntax.luma_mode_rates(&leaf).unwrap();
            let mut constant = None;
            for (&y_mode, index) in INTRA_MODES.iter().flat_map(|mode| [(mode, 0), (mode, 2)]) {
                let directional = y_mode.is_directional();
                let deltas = if directional { -3..=3 } else { 0..=0 };
                for (angle_delta, secondary) in deltas.flat_map(|d| [(d, false), (d, true)]) {
                    let modes = IntraModes {
                        mrl: Mrl { index, secondary },
                        ..mode(y_mode, angle_delta)
                    };
                    if !directional && index > 0 || secondary && index == 0 {
                        continue;
                    }
                    let mut sink = crate::rd::coeff_rate::RateSink::frozen();
                    syntax.write_intra_modes(&leaf, modes, &mut sink).unwrap();
                    let rate = rates.of(modes).unwrap();
                    let shared = sink.bits.0 - rate.0;
                    assert_eq!(*constant.get_or_insert(shared), shared, "{modes:?}");
                    indexes.insert(rate.0);
                }
            }
        }
        assert!(indexes.len() > 20, "{indexes:?}");
    }

    /// Chroma that follows the detail of the luma gets CFL although no luma mode
    /// predicts that detail and the leaf itself is not coded yet, and flat chroma
    /// gets the mode of the least rate.
    #[test]
    fn chroma_mode_follows_the_source_luma_and_the_rate() {
        let config = Config::new(64, 64);
        let preset = crate::preset::PRESETS[6];
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let choose = |base: IntraModes, detail: u64| {
            let mut rng = Rng::new(7);
            let cells: Vec<u16> = (0..32 * 32)
                .map(|_| (128 + rng.below(detail + 1)) as u16)
                .collect();
            let planes = [
                (0..64 * 64)
                    .map(|i| cells[i / 128 * 32 + i % 64 / 2])
                    .collect(),
                cells.iter().map(|cell| cell / 2 + 32).collect(),
                cells.iter().map(|cell| 224 - cell / 2).collect(),
            ];
            let frame = SourceFrame::new(&config, 0, planes.clone()).unwrap();
            let source = Source::new(&frame, config.chroma, 64, 64);
            let chroma = ChromaFormatIdc::Yuv420;
            let mut syntax = syntax_of(&source, chroma, 120, TxMode::Select);
            let mut coded = planes;
            for row in coded[0].chunks_mut(64).skip(32) {
                row[32..].fill(0);
            }
            for (plane, samples) in [PlaneId::Y, PlaneId::U, PlaneId::V].iter().zip(&coded) {
                syntax.samples.write_plane(*plane, samples);
            }
            let half = syntax
                .children(syntax.superblock_root(0, 0), Partition::Horz)
                .unwrap()[1];
            let leaf = syntax.children(half, Partition::Vert).unwrap()[1];
            let leaf = syntax.leaf(leaf).unwrap();
            let mut coder = SourceResidualCoder::new((1, 1), 120, BitDepth::Eight, &preset, lambda);
            let mode = best_chroma_mode(&mut syntax, &mut coder, &leaf, base).unwrap();
            let rate = move |uv_mode| {
                let modes = IntraModes { uv_mode, ..base };
                syntax.chroma_mode_rate(&leaf, modes).unwrap().0
            };
            (mode, rate)
        };
        for y_mode in [IntraMode::Dc, IntraMode::Vertical, IntraMode::D135] {
            let base = IntraModes {
                y_mode,
                ..IntraModes::DC
            };
            assert_eq!(choose(base, 64).0, ChromaMode::CflDerived, "{y_mode:?}");
            let (mode, mut rate) = choose(base, 0);
            let same = ChromaMode::Intra(y_mode);
            let rates = [
                ChromaMode::Intra(IntraMode::Dc),
                same,
                ChromaMode::CflDerived,
            ];
            let least = rates.map(&mut rate).into_iter().min();
            assert_eq!(Some(rate(mode)), least, "{y_mode:?}: {mode:?}");
        }
    }

    /// On stripes between the plain modes, the refinement ends at the direction
    /// with the least score of all.
    #[test]
    fn refinement_ends_at_the_best_direction() {
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        for y_mode in [IntraMode::D113, IntraMode::D135, IntraMode::D157] {
            for angle_delta in -3..=3 {
                let luma = crate::test_support::stripes(y_mode, angle_delta);
                let mut syntax = test_syntax(120, TxMode::Select, &luma);
                syntax.samples.write_plane(PlaneId::Y, &luma);
                let mut node = syntax.superblock_root(0, 0);
                for (partition, child) in [(Partition::Horz, 1), (Partition::Vert, 1)] {
                    node = syntax.children(node, partition).unwrap()[child];
                }
                let leaf = syntax.leaf(node).unwrap();
                let mut block = syntax.fast_intra_block(&leaf).unwrap();
                let modes = FastModes::new(&syntax, block.as_ref()).unwrap();
                let list = modes.as_slice();
                let rates = IntraRates::new(&mut syntax, lambda, &leaf).unwrap();
                let refined = [0, 2].map(|keep| {
                    let scores = score_intra_modes(
                        &mut syntax,
                        None,
                        &rates,
                        (&leaf, block.as_mut()),
                        list,
                        (keep, true),
                    )
                    .unwrap();
                    let found = (&scores, modes.direction, true);
                    let best = refine_direction(&mut syntax, None, &rates, &leaf, found).unwrap();
                    best.score()
                });
                let scores = INTRA_MODES.iter().flat_map(|&y_mode| {
                    let deltas = if y_mode.is_directional() {
                        -3..=3
                    } else {
                        0..=0
                    };
                    deltas.map(move |angle_delta| IntraModes {
                        y_mode,
                        angle_delta,
                        ..IntraModes::DC
                    })
                });
                let least = scores
                    .filter_map(|modes| ScoredIntra::of(&mut syntax, &leaf, modes, &rates).unwrap())
                    .map(|scored| scored.score())
                    .min();
                assert_eq!(refined.map(Some), [least; 2], "{y_mode:?} {angle_delta}");
            }
        }
    }

    #[test]
    fn fast_md_lossless_round_trip_matches_source() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            for preset in [6, 8, 10] {
                let mut cfg = Config::new(72, 48);
                cfg.preset = Preset::new(preset).unwrap();
                cfg.bit_depth = bit_depth;
                cfg.chroma = PixelFormat::Yuv420;
                cfg.rate_control = RateControlMode::ConstantQp { qp: 0 };
                let frames = moving_frames(&cfg, 4);
                let mut source = Vec::new();
                for frame in &frames {
                    source.extend(raw_bytes(
                        frame.samples().iter().map(Vec::as_slice),
                        bit_depth,
                    ));
                }
                let stream = encode_units(&cfg, frames).concat();
                assert_same_samples(
                    &decode(&stream),
                    &source,
                    &format!("lossless p{preset} {bit_depth:?}"),
                );
            }
        }
    }

    #[test]
    fn push_screen_intra_guards_palette_fsc_by_lossless() {
        let mut luma = vec![20u16; 64 * 64];
        for r in 0..16 {
            for c in 0..16 {
                luma[r * 64 + c] = [20, 80, 160, 230][(r + c) & 3];
            }
        }
        let source = Samples::with_luma(&luma, 64, BitDepth::Eight).source();
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                fsc: true,
                screen_content: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let core = build_key_frame_header(
            &seq,
            100,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: TxMode::Select,
                allow_screen_content_tools: true,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        syntax.samples.set_source(&source).unwrap();
        syntax.begin_superblock(syntax.superblock_root(0, 0));
        let leaf = leaf_of_size(&syntax, 16, 16);

        let mut preset = crate::preset::SCREEN_PRESETS[8];
        (preset.fsc, preset.palette) = (true, true);
        let lambda = Lambda::from_qindex(100, BitDepth::Eight).unwrap();
        let mut coder = SourceResidualCoder::new((1, 1), 100, BitDepth::Eight, &preset, lambda);
        let inputs = FastMdInputs {
            level: 3,
            context: crate::preset::PresetContext::default(),
            preset: &preset,
            motion: None,
            open_loop: &[],
            reference_intra: None,
            far_references: false,
        };
        let block = syntax.fast_intra_block(&leaf).unwrap();
        let modes = FastModes::new(&syntax, block.as_ref()).unwrap();
        let mut cands = vec![LeafChoice::largest(IntraModes::DC)];
        let screen = (&leaf, block.as_ref(), &modes);
        push_screen_intra(&mut syntax, &mut coder, &inputs, screen, &mut cands).unwrap();
        let lossy_palettes: Vec<_> = cands
            .iter()
            .filter(|c| c.intra_modes().palette.is_some())
            .collect();
        assert!(!lossy_palettes.is_empty());
        assert!(lossy_palettes.iter().all(|c| c.intra_modes().fsc));
        assert!(
            cands
                .iter()
                .any(|c| c.intra_modes().palette.is_none() && c.intra_modes().fsc)
        );

        coder.lossless = true;
        let mut lossless_cands = vec![LeafChoice::largest(IntraModes::DC)];
        push_screen_intra(
            &mut syntax,
            &mut coder,
            &inputs,
            screen,
            &mut lossless_cands,
        )
        .unwrap();
        let lossless_palettes: Vec<_> = lossless_cands
            .iter()
            .filter(|c| c.intra_modes().palette.is_some())
            .collect();
        assert!(!lossless_palettes.is_empty());
        assert!(lossless_palettes.iter().all(|c| !c.intra_modes().fsc));
    }

    #[test]
    fn luma_mode_rates_match_writer_with_dip_and_fsc() {
        let luma = [128u16; 64 * 64];
        let source = Samples::with_luma(&luma, 64, BitDepth::Eight).source();
        let mut syntax = syntax_with_tools(
            &source,
            ChromaFormatIdc::Monochrome,
            120,
            TxMode::Select,
            EncoderToolFlags {
                mrls: true,
                dip: true,
                idtx_intra: true,
                ibp: true,
                ..EncoderToolFlags::default()
            },
        );
        let half = syntax
            .children(syntax.superblock_root(0, 0), Partition::Horz)
            .unwrap()[0];
        let leaf = syntax
            .leaf(syntax.children(half, Partition::Vert).unwrap()[0])
            .unwrap();
        let rates = syntax.luma_mode_rates(&leaf).unwrap();
        let mut constant = None;
        for fsc in [false, true] {
            for &y_mode in &INTRA_MODES {
                let modes = IntraModes {
                    y_mode,
                    fsc,
                    ..IntraModes::DC
                };
                let mut sink = crate::rd::coeff_rate::RateSink::frozen();
                syntax.write_intra_modes(&leaf, modes, &mut sink).unwrap();
                let shared = sink.bits.0 - rates.of(modes).unwrap().0;
                assert_eq!(*constant.get_or_insert(shared), shared, "{modes:?}");
            }
            for mode in 0..syntax.dip_modes().unwrap() {
                for transpose in [false, true] {
                    let modes = IntraModes {
                        fsc,
                        dip: Some(Dip { mode, transpose }),
                        ..IntraModes::DC
                    };
                    let mut sink = crate::rd::coeff_rate::RateSink::frozen();
                    syntax.write_intra_modes(&leaf, modes, &mut sink).unwrap();
                    let shared = sink.bits.0 - rates.of(modes).unwrap().0;
                    assert_eq!(*constant.get_or_insert(shared), shared, "{modes:?}");
                }
            }
        }
    }

    #[test]
    fn waip_wraparound_and_ibp_even_step_refinement() {
        let luma = crate::test_support::stripes(IntraMode::D203, 1);
        let source = Samples::with_luma(&luma, 64, BitDepth::Eight).source();
        let mut syntax = syntax_with_tools(
            &source,
            ChromaFormatIdc::Monochrome,
            120,
            TxMode::Select,
            EncoderToolFlags {
                ibp: true,
                ..EncoderToolFlags::default()
            },
        );
        syntax.samples.write_plane(PlaneId::Y, &luma);
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let q0 = syntax
            .children(syntax.superblock_root(0, 0), Partition::Horz)
            .unwrap()[1];
        let q1 = syntax.children(q0, Partition::Vert).unwrap()[1];
        let sq = syntax.leaf(q1).unwrap();
        let rect = syntax
            .leaf(syntax.children(q1, Partition::Horz).unwrap()[1])
            .unwrap();
        for (leaf, expected_wrapped) in [(rect, true), (sq, false)] {
            let rates = IntraRates::new(&mut syntax, lambda, &leaf).unwrap();
            let dir0 = Direction::of(IntraMode::D45)
                .unwrap()
                .next_wrapped(-3, false)
                .unwrap();
            let s0 = ScoredIntra::of(
                &mut syntax,
                &leaf,
                IntraModes {
                    y_mode: dir0.mode().0,
                    angle_delta: dir0.mode().1,
                    ..IntraModes::DC
                },
                &rates,
            )
            .unwrap()
            .unwrap();
            let scores = IntraScores {
                best: s0,
                direction: Some(s0),
            };
            let best =
                refine_direction(&mut syntax, None, &rates, &leaf, (&scores, None, true)).unwrap();
            let chosen = best.choice.intra_modes();
            assert_eq!(
                chosen.y_mode == IntraMode::D203,
                expected_wrapped,
                "{chosen:?}"
            );
        }
    }
}
